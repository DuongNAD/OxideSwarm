package com.oxideswarm.control.session

import com.oxideswarm.control.api.ApprovedMember
import com.oxideswarm.control.api.CancelTaskOutcome
import com.oxideswarm.control.api.ClusterProfile
import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.ControlApi
import com.oxideswarm.control.api.ControlCallMeta
import com.oxideswarm.control.api.ControlDataSnapshot
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlFormatting
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.CreatedInvite
import com.oxideswarm.control.api.DeviceIdentity
import com.oxideswarm.control.api.EnrollState
import com.oxideswarm.control.api.HandoverUpdate
import com.oxideswarm.control.api.InviteRevoked
import com.oxideswarm.control.api.ParsedInvite
import com.oxideswarm.control.api.PendingEnrollment
import com.oxideswarm.control.api.RejectedEnrollment
import com.oxideswarm.control.api.RenameOutcome
import com.oxideswarm.control.api.RevokeOutcome
import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.api.WorkerIdReleased
import com.oxideswarm.control.keys.ClusterStore
import com.oxideswarm.control.keys.OwnerConfirmation
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.util.concurrent.atomic.AtomicLong

/**
 * Clock abstraction injected into [ControlSession] and [com.oxideswarm.control.keys.KeyVault] so
 * Android callers pass [AndroidControlClock] (`SystemClock.elapsedRealtime()`, which keeps
 * counting in deep sleep) and JVM tests inject a deterministic fake clock (design 0130a §3–§6).
 */
interface ControlClock {
    /** Monotonic elapsed time since boot in milliseconds (must count across deep sleep). */
    fun elapsedRealtimeMs(): Long

    /** Wall-clock Unix time in milliseconds (matches `System.currentTimeMillis()`). */
    fun wallClockMs(): Long
}

enum class LockReason {
    INITIAL,
    MANUAL,
    SCREEN_OFF,
    BACKGROUND_TIMEOUT,
    KEY_INVALIDATED,
}

data class ConnectionInfo(
    val via: ConnectionVia? = null,
    val connectedAddr: String? = null,
    val lastGoodWallMs: Long? = null,
)

/**
 * User-facing error summary mapped from [ControlErrorKind] per design 0130a §5.
 *
 * When [kind] is [ControlErrorKind.CONNECTION_FAILED] or [ControlErrorKind.TIMEOUT],
 * [lastConnectedWallMs] carries the epoch millisecond timestamp of the last successful poll so
 * Android screens can format it in the user's locale or as relative time (never raw epoch ms
 * baked into text).
 */
data class ControlErrorInfo(
    val kind: ControlErrorKind,
    val rawMessage: String,
    val userHeadline: String,
    val userDetail: String? = null,
    val lastConnectedWallMs: Long? = null,
)

data class GoneWorkerNotice(
    val workerName: String,
    val noticedAtElapsedMs: Long,
)

/**
 * Top-level state machine observed by all Control screens (design 0130a §4).
 */
sealed class SessionState {
    object NoCluster : SessionState()

    data class Locked(
        val profile: ClusterProfile,
        val reason: LockReason = LockReason.INITIAL,
    ) : SessionState()

    data class Opening(
        val profile: ClusterProfile,
    ) : SessionState()

    data class Open(
        val profile: ClusterProfile,
        val identity: DeviceIdentity,
        val connection: ConnectionInfo,
        val data: ControlDataSnapshot? = null,
        val lastError: ControlErrorInfo? = null,
        val goneWorkers: List<GoneWorkerNotice> = emptyList(),
    ) : SessionState()
}

/**
 * Single coordinator between Control UI screens, [ClusterStore], and [ControlApi]
 * (design 0130a §3, §4, §5).
 *
 * Threading: pass a main-thread [scope] (such as a `ViewModel`'s `viewModelScope` or
 * `ProcessLifecycleOwner` main scope) on Android. All [_state] transitions use compare-and-set
 * (`MutableStateFlow.update`) gated on [epoch], so a concurrent [lockNow] / [onScreenOff] can
 * never be overwritten by a finishing background poll or mutation.
 *
 * Guarantees:
 * - One in-flight control request at a time (`requestMutex`); mutating actions wait for any
 *   running poll and then immediately refresh lists.
 * - Next poll starts 5 s after the previous poll completes; errors back off 5, 10, 20, 30 s with
 *   [refreshNow] waking immediately.
 * - Screen off, > 5 min background (`elapsedRealtime()` check + timer), or manual [lockNow]
 *   immediately calls non-blocking `api.clearSession()`, clears all screen data, and discards
 *   results of any superseded in-flight request.
 * - Handover updates in EITHER a successful reply (`meta.handover`) OR an error (`err.handover`)
 *   update the in-memory target immediately and attempt to persist `cluster.json`. If disk is
 *   full or read-only, the session stays open with the new address in memory and surfaces the
 *   storage error instead of crashing.
 * - Irreversible actions ([revokeMember] and [approveAdminEnrollment]) require a compile-time
 *   [OwnerConfirmation] created by [com.oxideswarm.control.keys.KeyVault.confirmOwner] (single-use,
 *   valid 60 s).
 * - Network change calls `api.resetConnection()` and polls immediately.
 */
class ControlSession(
    private val api: ControlApi,
    private val clusterStore: ClusterStore,
    private val clock: ControlClock,
    private val scope: CoroutineScope,
    private val delayFn: suspend (Long) -> Unit = { ms -> delay(ms) },
    private val autoStartPolling: Boolean = true,
) {
    private val requestMutex = Mutex()
    private val pairingMutex = Mutex()
    private val epoch = AtomicLong(0L)

    @Volatile
    private var unlockedMasterKeyHex: String? = null

    @Volatile
    private var backgroundedAtElapsedMs: Long? = null

    @Volatile
    private var isForeground: Boolean = true

    @Volatile
    private var pollJob: Job? = null

    @Volatile
    private var backgroundTimerJob: Job? = null

    @Volatile
    private var wakeSignal: CompletableDeferred<Unit> = CompletableDeferred()

    @Volatile
    private var pendingRefresh: Boolean = false

    @Volatile
    private var consecutiveErrorCount: Int = 0

    @Volatile
    private var previousWorkerNames: Set<String> = emptySet()

    private val _state = MutableStateFlow<SessionState>(SessionState.NoCluster)
    val state: StateFlow<SessionState> = _state.asStateFlow()

    /**
     * Loads `cluster.json` at app startup and transitions into [SessionState.NoCluster] or
     * [SessionState.Locked]. Throws [com.oxideswarm.control.keys.ClusterStoreCorruptException]
     * if `cluster.json` is unreadable so the UI can report it instead of overwriting it.
     */
    fun initialize(): SessionState {
        val profile = clusterStore.load()
        val next = if (profile == null) {
            SessionState.NoCluster
        } else {
            SessionState.Locked(profile, LockReason.INITIAL)
        }
        _state.update { next }
        return next
    }

    /**
     * Unlocks the native session with key material decrypted from `KeyVault` (always using the
     * pinned master key from `owner_key.bin`, never from `cluster.json`).
     *
     * Always wipes [keyMaterial] in `finally`.
     */
    suspend fun unlock(keyMaterial: UnlockedKeyMaterial): ControlResult<DeviceIdentity> {
        val profile = clusterStore.load() ?: run {
            keyMaterial.wipe()
            unlockedMasterKeyHex = null
            _state.update { SessionState.NoCluster }
            return ControlResult.Err(ControlErrorKind.INVALID_INPUT, "no cluster is paired")
        }
        val pinnedMasterHex = keyMaterial.pinnedMasterKeyHex
        val myEpoch = epoch.incrementAndGet()
        cancelBackgroundJobs()
        consecutiveErrorCount = 0
        previousWorkerNames = emptySet()
        _state.update { SessionState.Opening(profile) }

        val result = try {
            requestMutex.withLock {
                api.unlockSession(
                    lanAddr = profile.lanAddr,
                    p2pTicket = profile.p2pTicket,
                    masterKeyHex = pinnedMasterHex,
                    relayUrl = profile.relayUrl,
                    privateKey = keyMaterial.privateKey,
                )
            }
        } finally {
            keyMaterial.wipe()
        }

        if (epoch.get() != myEpoch) {
            // Locked/wiped while unlock was in progress.
            api.clearSession()
            return ControlResult.Err(
                ControlErrorKind.NOT_UNLOCKED,
                "session was locked while unlocking",
            )
        }

        return when (result) {
            is ControlResult.Ok -> {
                var opened = false
                _state.update { current ->
                    if (epoch.get() == myEpoch && current is SessionState.Opening) {
                        opened = true
                        SessionState.Open(
                            profile = profile,
                            identity = result.data,
                            connection = ConnectionInfo(),
                            data = null,
                            lastError = null,
                        )
                    } else {
                        current
                    }
                }
                if (!opened) {
                    api.clearSession()
                    return ControlResult.Err(
                        ControlErrorKind.NOT_UNLOCKED,
                        "session was locked while unlocking",
                    )
                }
                unlockedMasterKeyHex = pinnedMasterHex
                if (isForeground && autoStartPolling) {
                    startPollingLoop(myEpoch)
                }
                result
            }
            is ControlResult.Err -> {
                api.clearSession()
                unlockedMasterKeyHex = null
                _state.update { current ->
                    if (epoch.get() == myEpoch) {
                        SessionState.Locked(profile, LockReason.INITIAL)
                    } else {
                        current
                    }
                }
                result
            }
        }
    }

    /**
     * Immediately wipes the native session (`api.clearSession()`), cancels timers/polling, and
     * clears all in-memory lists from [state]. Never waits for a running request.
     */
    fun lockNow(reason: LockReason = LockReason.MANUAL) {
        epoch.incrementAndGet()
        unlockedMasterKeyHex = null
        backgroundedAtElapsedMs = null
        consecutiveErrorCount = 0
        previousWorkerNames = emptySet()
        cancelBackgroundJobs()
        api.clearSession()
        _state.update { current ->
            val profile = profileOf(current)
            if (profile != null) {
                SessionState.Locked(profile, reason)
            } else {
                SessionState.NoCluster
            }
        }
    }

    /**
     * Called from `ACTION_SCREEN_OFF` receiver: wipes at once (design 0130a §3).
     */
    fun onScreenOff() {
        lockNow(LockReason.SCREEN_OFF)
    }

    /**
     * Called when the activity enters the background: stops foreground polling, records
     * `elapsedRealtime()`, and arms the 5-minute lock timer (design 0130a §3).
     */
    fun onBackgrounded() {
        isForeground = false
        pollJob?.cancel()
        pollJob = null
        val st = _state.value
        if (st !is SessionState.Open && st !is SessionState.Opening) {
            return
        }
        val bgAt = clock.elapsedRealtimeMs()
        backgroundedAtElapsedMs = bgAt
        val myEpoch = epoch.get()
        backgroundTimerJob?.cancel()
        backgroundTimerJob = scope.launch {
            delayFn(BACKGROUND_LOCK_TIMEOUT_MS)
            if (epoch.get() == myEpoch && !isForeground) {
                lockNow(LockReason.BACKGROUND_TIMEOUT)
            }
        }
    }

    /**
     * Called before drawing when returning to the foreground (design 0130a §3).
     *
     * Checks `clock.elapsedRealtimeMs() - backgroundedAt > 5 min` synchronously so even if
     * Android froze the process and delayed the timer, the key is wiped before anything renders.
     * Returns `true` if the session remains open, `false` if locked or no cluster exists.
     */
    fun onForegrounded(): Boolean {
        isForeground = true
        backgroundTimerJob?.cancel()
        backgroundTimerJob = null
        val bgAt = backgroundedAtElapsedMs
        backgroundedAtElapsedMs = null
        if (bgAt != null) {
            val elapsed = clock.elapsedRealtimeMs() - bgAt
            if (elapsed > BACKGROUND_LOCK_TIMEOUT_MS) {
                lockNow(LockReason.BACKGROUND_TIMEOUT)
                return false
            }
        }
        val st = _state.value
        if (st is SessionState.Open) {
            if (autoStartPolling) {
                startPollingLoop(epoch.get())
            }
            return true
        }
        return false
    }

    /**
     * Called from `ConnectivityManager.NetworkCallback`: drops remembered route/connection without
     * locking and triggers an immediate poll (design 0130a §4).
     */
    fun onNetworkChanged() {
        val myEpoch = epoch.get()
        if (_state.value !is SessionState.Open) {
            return
        }
        scope.launch {
            api.resetConnection()
            if (epoch.get() == myEpoch) {
                refreshNow()
            }
        }
    }

    /**
     * Wakes the poll loop immediately ("Try now" button or after network change).
     */
    fun refreshNow() {
        pendingRefresh = true
        wakeSignal.complete(Unit)
    }

    /**
     * Runs one single refresh cycle (acquiring `requestMutex` so two polls never overlap).
     * Exposed so tests and screens can await an explicit refresh cleanly.
     */
    suspend fun pollOnce(): Boolean {
        val myEpoch = epoch.get()
        if (_state.value !is SessionState.Open) return false
        return requestMutex.withLock {
            if (epoch.get() != myEpoch) {
                return@withLock false
            }
            var handoverPersistErr: ControlErrorInfo? = null
            val statusRes = api.clusterStatus()
            if (epoch.get() != myEpoch) {
                return@withLock false
            }
            handleHandoverIfPresent(statusRes.handoverUpdate, myEpoch)?.let { handoverPersistErr = it }
            if (epoch.get() != myEpoch) {
                return@withLock false
            }
            when (statusRes) {
                is ControlResult.Err -> {
                    if (statusRes.kind == ControlErrorKind.NOT_UNLOCKED) {
                        lockNow(LockReason.MANUAL)
                        return@withLock false
                    }
                    consecutiveErrorCount += 1
                    updateOpenStateIfEpoch(myEpoch) { currentOpen ->
                        val errInfo = formatError(
                            statusRes.kind,
                            statusRes.message,
                            currentOpen.connection.lastGoodWallMs,
                        )
                        currentOpen.copy(lastError = errInfo)
                    }
                    false
                }
                is ControlResult.Ok -> {
                    val status = statusRes.data
                    val pendingRes = api.listPendingEnrollments()
                    if (epoch.get() != myEpoch) return@withLock false
                    handleHandoverIfPresent(pendingRes.handoverUpdate, myEpoch)?.let { handoverPersistErr = it }
                    if (epoch.get() != myEpoch) return@withLock false

                    val membersRes = api.listMembers()
                    if (epoch.get() != myEpoch) return@withLock false
                    handleHandoverIfPresent(membersRes.handoverUpdate, myEpoch)?.let { handoverPersistErr = it }
                    if (epoch.get() != myEpoch) return@withLock false

                    val invitesRes = api.listInvites()
                    if (epoch.get() != myEpoch) return@withLock false
                    handleHandoverIfPresent(invitesRes.handoverUpdate, myEpoch)?.let { handoverPersistErr = it }
                    if (epoch.get() != myEpoch) return@withLock false

                    for (sub in listOf(pendingRes, membersRes, invitesRes)) {
                        if (sub is ControlResult.Err && sub.kind == ControlErrorKind.NOT_UNLOCKED) {
                            lockNow(LockReason.MANUAL)
                            return@withLock false
                        }
                    }

                    consecutiveErrorCount = 0
                    val nowWall = clock.wallClockMs()
                    val nowElapsed = clock.elapsedRealtimeMs()
                    val currentNames = status.workers.map { it.name }.toSet()
                    val newlyGone = previousWorkerNames
                        .filter { it !in currentNames }
                        .map { GoneWorkerNotice(it, nowElapsed) }
                    previousWorkerNames = currentNames
                    val meta = latestMeta(statusRes.meta, pendingRes, membersRes, invitesRes)

                    updateOpenStateIfEpoch(myEpoch) { currentOpen ->
                        val prevData = currentOpen.data
                        val retainedGone = (currentOpen.goneWorkers + newlyGone)
                            .filter { nowElapsed - it.noticedAtElapsedMs < GONE_WORKER_DISPLAY_MS }
                            .filter { it.workerName !in currentNames }
                            .distinctBy { it.workerName }
                        val snapshot = ControlDataSnapshot(
                            status = status,
                            pending = (pendingRes as? ControlResult.Ok)?.data ?: prevData?.pending.orEmpty(),
                            members = (membersRes as? ControlResult.Ok)?.data ?: prevData?.members.orEmpty(),
                            invites = (invitesRes as? ControlResult.Ok)?.data ?: prevData?.invites.orEmpty(),
                            updatedAtWallMs = nowWall,
                        )
                        val nextConn = ConnectionInfo(
                            via = meta?.via ?: currentOpen.connection.via,
                            connectedAddr = meta?.connectedAddr ?: currentOpen.connection.connectedAddr,
                            lastGoodWallMs = nowWall,
                        )
                        currentOpen.copy(
                            connection = nextConn,
                            data = snapshot,
                            lastError = handoverPersistErr,
                            goneWorkers = retainedGone,
                        )
                    }
                    true
                }
            }
        }
    }

    /**
     * Current delay before the next poll based on consecutive error count (design 0130a §4):
     * 5 s after success, and 5, 10, 20, 30 s after errors.
     */
    fun nextPollDelayMs(): Long {
        if (consecutiveErrorCount <= 0) {
            return POLL_INTERVAL_MS
        }
        val idx = (consecutiveErrorCount - 1).coerceIn(0, ERROR_BACKOFF_MS.lastIndex)
        return ERROR_BACKOFF_MS[idx]
    }

    // =========================================================================
    // Mutating operations: serialize behind any running poll, then refresh lists
    // =========================================================================

    /**
     * Approves a non-admin pending enrollment (e.g. `worker` or `client`).
     *
     * Refuses immediately if [pending] grants the `admin` role — approving an admin requires a
     * fresh [OwnerConfirmation] via [approveAdminEnrollment] (design 0130a §3).
     */
    suspend fun approveEnrollment(
        pending: PendingEnrollment,
        rawPairingCode: String,
        masterFingerprint: String? = null,
    ): ControlResult<ApprovedMember> {
        if (pending.grantsAdmin) {
            return ControlResult.Err(
                ControlErrorKind.INVALID_INPUT,
                "approving an admin member requires owner confirmation; use approveAdminEnrollment",
            )
        }
        val code = ControlFormatting.parseSixDigitCode(rawPairingCode)
            ?: return ControlResult.Err(
                ControlErrorKind.INVALID_INPUT,
                "pairing code must contain exactly 6 digits",
            )
        return runMutationAndRefresh { api.approveEnrollment(pending.pendingId, code, masterFingerprint) }
    }

    /**
     * Approves a pending enrollment that grants the `admin` role (design 0130a §3).
     *
     * Requires a compile-time single-use [OwnerConfirmation] freshly obtained from
     * [com.oxideswarm.control.keys.KeyVault.confirmOwner] within the last 60 s.
     */
    suspend fun approveAdminEnrollment(
        pending: PendingEnrollment,
        rawPairingCode: String,
        confirmation: OwnerConfirmation,
        masterFingerprint: String? = null,
    ): ControlResult<ApprovedMember> {
        val code = ControlFormatting.parseSixDigitCode(rawPairingCode)
            ?: return ControlResult.Err(
                ControlErrorKind.INVALID_INPUT,
                "pairing code must contain exactly 6 digits",
            )
        val confirmErr = consumeConfirmationOrErr(confirmation)
        if (confirmErr != null) {
            return confirmErr
        }
        return runMutationAndRefresh { api.approveEnrollment(pending.pendingId, code, masterFingerprint) }
    }

    suspend fun rejectEnrollment(pendingId: String): ControlResult<RejectedEnrollment> =
        runMutationAndRefresh { api.rejectEnrollment(pendingId) }

    suspend fun renameMember(target: String, newName: String): ControlResult<RenameOutcome> =
        runMutationAndRefresh { api.renameMember(target, newName) }

    /**
     * Revokes a member from the cluster (design 0130a §3).
     *
     * Requires a compile-time single-use [OwnerConfirmation] freshly obtained from
     * [com.oxideswarm.control.keys.KeyVault.confirmOwner] within the last 60 s.
     */
    suspend fun revokeMember(
        target: String,
        confirmation: OwnerConfirmation,
    ): ControlResult<RevokeOutcome> {
        val confirmErr = consumeConfirmationOrErr(confirmation)
        if (confirmErr != null) {
            return confirmErr
        }
        return runMutationAndRefresh { api.revokeMember(target) }
    }

    suspend fun createInvite(
        rolesCsv: String,
        maxUses: Int = 1,
        expiresInSecs: Long,
        requireApproval: Boolean = true,
    ): ControlResult<CreatedInvite> {
        val hasAdminRole = rolesCsv
            .split(',')
            .any { it.trim().equals("admin", ignoreCase = true) }
        if (hasAdminRole) {
            return ControlResult.Err(
                ControlErrorKind.INVALID_INPUT,
                "invites granting the admin role cannot be created from the phone",
            )
        }
        return runMutationAndRefresh { api.createInvite(rolesCsv, maxUses, expiresInSecs, requireApproval) }
    }

    suspend fun revokeInvite(inviteId: String): ControlResult<InviteRevoked> =
        runMutationAndRefresh { api.revokeInvite(inviteId) }

    suspend fun cancelTask(taskId: String): ControlResult<CancelTaskOutcome> =
        runMutationAndRefresh { api.cancelTask(taskId) }

    suspend fun releaseWorkerId(workerId: String): ControlResult<WorkerIdReleased> =
        runMutationAndRefresh { api.releaseWorkerId(workerId) }

    // =========================================================================
    // Pairing workflow helpers (design 0130a §5 & §6)
    // =========================================================================

    suspend fun previewInvite(inviteToken: String): ControlResult<ParsedInvite> =
        api.parseInvite(inviteToken)

    /**
     * Begins or resumes pairing:
     * 1. Rejects expired invites immediately.
     * 2. Uses [existingKeyMaterial] if retrying/resuming after crash; otherwise generates a fresh
     *    32-byte keypair and persists it encrypted via [saveEncryptedKey] **BEFORE** sending the
     *    enrollment request to the master (design 0130a §5).
     * 3. Zeroes all private key bytes in `finally`.
     */
    suspend fun startPairing(
        parsedInvite: ParsedInvite,
        rawInviteToken: String,
        deviceName: String,
        saveEncryptedKey: suspend (privateKey: ByteArray, pinnedMasterKeyHex: String) -> Unit,
        existingKeyMaterial: UnlockedKeyMaterial? = null,
        relayUrl: String? = null,
        isCancelled: () -> Boolean = { false },
    ): ControlResult<EnrollState> = pairingMutex.withLock {
        if (isCancelled()) {
            existingKeyMaterial?.wipe()
            return@withLock ControlResult.Ok(EnrollState.Cancelled)
        }
        if (parsedInvite.expired) {
            existingKeyMaterial?.wipe()
            return@withLock ControlResult.Err(ControlErrorKind.INVALID_INPUT, "invite has expired")
        }
        val cleanName = deviceName.trim()
        if (cleanName.isEmpty()) {
            existingKeyMaterial?.wipe()
            return@withLock ControlResult.Err(ControlErrorKind.INVALID_INPUT, "device name must not be blank")
        }

        val privateKey: ByteArray = if (existingKeyMaterial != null) {
            existingKeyMaterial.privateKey.copyOf()
        } else {
            val generated = api.generateKeypair()
                ?: return@withLock ControlResult.Err(ControlErrorKind.INTERNAL, "failed to generate device keypair")
            try {
                // Save encrypted BEFORE sending the enroll request so a crash after approval
                // never leaves an enrolled member without its private key.
                saveEncryptedKey(generated, parsedInvite.masterKeyHex)
            } catch (e: Exception) {
                generated.fill(0)
                return@withLock ControlResult.Err(
                    ControlErrorKind.INTERNAL,
                    "failed to save encrypted key before enrollment: ${e.message ?: e::class.java.simpleName}",
                )
            }
            generated
        }

        try {
            api.startEnroll(
                inviteToken = rawInviteToken,
                privateKey = privateKey,
                deviceName = cleanName,
                relayUrl = relayUrl,
            )
        } finally {
            privateKey.fill(0)
            existingKeyMaterial?.wipe()
        }
    }

    /**
     * Polls the active enrollment. When the master approves (`EnrollState.Enrolled`), writes
     * `cluster.json` immediately and transitions to [SessionState.Locked] ready to unlock.
     */
    suspend fun pollPairing(
        clusterName: String,
        relayUrl: String? = null,
    ): ControlResult<EnrollState> = pairingMutex.withLock {
        val res = api.pollEnroll()
        if (res is ControlResult.Ok && res.data is EnrollState.Enrolled) {
            persistEnrolledCluster(clusterName, res.data, relayUrl)
        }
        res
    }

    /**
     * Cancels an in-progress enrollment.
     *
     * Serialized via [pairingMutex] with [startPairing] and [pollPairing] so a cancel tapped
     * while `startEnroll` is in flight waits for `startEnroll` to return before calling
     * `cancelEnroll` and deleting the key (preventing a member approved without a key).
     *
     * If approval had already arrived before cancel (`EnrollState.Enrolled`), persists
     * `cluster.json` and preserves the key instead of deleting it! Only calls [deleteEncryptedKey]
     * when the enrollment was actually cancelled/not enrolled.
     */
    suspend fun cancelPairing(
        clusterName: String,
        relayUrl: String? = null,
        deleteEncryptedKey: () -> Unit,
    ): ControlResult<EnrollState> = pairingMutex.withLock {
        val res = api.cancelEnroll()
        if (res is ControlResult.Ok && res.data is EnrollState.Enrolled) {
            persistEnrolledCluster(clusterName, res.data, relayUrl)
        } else {
            deleteEncryptedKey()
        }
        res
    }

    /**
     * Removes the paired cluster from this phone (design 0130a §5 "Remove this cluster"):
     * wipes native session, deletes encrypted key + Keystore entry, deletes `cluster.json`, and
     * enters [SessionState.NoCluster].
     */
    fun removeCluster(deleteEncryptedKey: () -> Unit) {
        epoch.incrementAndGet()
        unlockedMasterKeyHex = null
        backgroundedAtElapsedMs = null
        consecutiveErrorCount = 0
        previousWorkerNames = emptySet()
        cancelBackgroundJobs()
        api.clearSession()
        deleteEncryptedKey()
        clusterStore.delete()
        _state.update { SessionState.NoCluster }
    }

    // =========================================================================
    // Internal helpers
    // =========================================================================

    private fun consumeConfirmationOrErr(confirmation: OwnerConfirmation): ControlResult.Err? {
        if (_state.value !is SessionState.Open) {
            return ControlResult.Err(ControlErrorKind.NOT_UNLOCKED, "session is locked")
        }
        val expectedMaster = unlockedMasterKeyHex
        if (expectedMaster == null || confirmation.pinnedMasterKeyHex != expectedMaster) {
            return ControlResult.Err(
                ControlErrorKind.INVALID_INPUT,
                "owner confirmation does not match the active cluster; confirm again",
            )
        }
        if (!confirmation.tryConsume(clock.elapsedRealtimeMs())) {
            return ControlResult.Err(
                ControlErrorKind.INVALID_INPUT,
                "owner confirmation expired or was already used; confirm again",
            )
        }
        return null
    }

    private fun persistEnrolledCluster(
        clusterName: String,
        enrolled: EnrollState.Enrolled,
        relayUrl: String?,
    ) {
        val profile = ClusterProfile(
            name = clusterName.trim().ifEmpty { "OxideSwarm" },
            lanAddr = enrolled.lanAddr,
            p2pTicket = enrolled.p2pTicket,
            relayUrl = relayUrl?.trim()?.takeIf { it.isNotEmpty() },
            memberId = enrolled.memberId,
            pairedAtEpochSec = clock.wallClockMs() / 1000L,
        )
        clusterStore.save(profile)
        _state.update { SessionState.Locked(profile, LockReason.INITIAL) }
    }

    private suspend fun <T> runMutationAndRefresh(
        op: suspend () -> ControlResult<T>,
    ): ControlResult<T> {
        val myEpoch = epoch.get()
        if (_state.value !is SessionState.Open) {
            return ControlResult.Err(ControlErrorKind.NOT_UNLOCKED, "session is locked")
        }
        val res = requestMutex.withLock {
            if (epoch.get() != myEpoch) {
                return@withLock ControlResult.Err(
                    ControlErrorKind.NOT_UNLOCKED,
                    "session was locked before the request was sent",
                )
            }
            val outcome = op()
            if (epoch.get() != myEpoch) {
                return@withLock ControlResult.Err(
                    ControlErrorKind.NOT_UNLOCKED,
                    LOCKED_AFTER_SEND_MESSAGE,
                )
            }
            handleHandoverIfPresent(outcome.handoverUpdate, myEpoch)
            outcome
        }
        if (epoch.get() != myEpoch) {
            return ControlResult.Err(ControlErrorKind.NOT_UNLOCKED, LOCKED_AFTER_SEND_MESSAGE)
        }
        if (res is ControlResult.Ok) {
            pollOnce()
        } else if (res is ControlResult.Err && res.kind == ControlErrorKind.NOT_UNLOCKED) {
            lockNow(LockReason.MANUAL)
        }
        return res
    }

    /**
     * Applies a master handover update to in-memory state and native target immediately, then
     * attempts to persist `cluster.json`. Never throws on a full or unwritable disk: keeps the
     * session open with the new address in memory and returns a [ControlErrorInfo] to display.
     */
    private suspend fun handleHandoverIfPresent(
        update: HandoverUpdate?,
        myEpoch: Long,
    ): ControlErrorInfo? {
        if (update == null || epoch.get() != myEpoch) return null
        val current = profileOf(_state.value) ?: return null
        val updated = ClusterStore.computeHandover(current, update)
        if (epoch.get() != myEpoch) return null

        var persistError: ControlErrorInfo? = null
        if (updated != current) {
            try {
                clusterStore.save(updated)
            } catch (e: Exception) {
                val detail = e.message ?: e::class.java.simpleName
                persistError = ControlErrorInfo(
                    kind = ControlErrorKind.INTERNAL,
                    rawMessage = detail,
                    userHeadline = "Master moved, but the new address could not be saved",
                    userDetail = detail,
                )
            }
        }
        if (epoch.get() != myEpoch) return null

        updateOpenStateIfEpoch(myEpoch) { open ->
            open.copy(
                profile = updated,
                lastError = persistError ?: open.lastError,
            )
        }
        api.updateTarget(updated.lanAddr, updated.p2pTicket, updated.relayUrl)
        return persistError
    }

    private fun startPollingLoop(myEpoch: Long) {
        pollJob?.cancel()
        pollJob = scope.launch {
            while (isActive && epoch.get() == myEpoch && isForeground) {
                pendingRefresh = false
                try {
                    pollOnce()
                } catch (c: CancellationException) {
                    throw c
                } catch (e: Exception) {
                    consecutiveErrorCount += 1
                    val detail = e.message ?: e::class.java.simpleName
                    updateOpenStateIfEpoch(myEpoch) { open ->
                        open.copy(
                            lastError = formatError(
                                ControlErrorKind.INTERNAL,
                                detail,
                                open.connection.lastGoodWallMs,
                            ),
                        )
                    }
                }
                if (epoch.get() != myEpoch || !isForeground) {
                    break
                }
                if (pendingRefresh) {
                    continue
                }
                val waitMs = nextPollDelayMs()
                val wake = CompletableDeferred<Unit>()
                wakeSignal = wake
                val timer = launch {
                    delayFn(waitMs)
                    wake.complete(Unit)
                }
                try {
                    wake.await()
                } finally {
                    timer.cancel()
                }
            }
        }
    }

    private fun cancelBackgroundJobs() {
        pollJob?.cancel()
        pollJob = null
        backgroundTimerJob?.cancel()
        backgroundTimerJob = null
        wakeSignal.complete(Unit)
    }

    private fun updateOpenStateIfEpoch(
        myEpoch: Long,
        transform: (SessionState.Open) -> SessionState.Open,
    ) {
        _state.update { current ->
            if (epoch.get() == myEpoch && current is SessionState.Open) {
                transform(current)
            } else {
                current
            }
        }
    }

    private fun profileOf(st: SessionState): ClusterProfile? =
        when (st) {
            is SessionState.NoCluster -> null
            is SessionState.Locked -> st.profile
            is SessionState.Opening -> st.profile
            is SessionState.Open -> st.profile
        }

    private fun latestMeta(
        first: ControlCallMeta?,
        vararg others: ControlResult<*>,
    ): ControlCallMeta? {
        var latest = first
        for (res in others) {
            if (res is ControlResult.Ok && res.meta != null) {
                latest = res.meta
            }
        }
        return latest
    }

    companion object {
        const val POLL_INTERVAL_MS: Long = 5_000L
        const val BACKGROUND_LOCK_TIMEOUT_MS: Long = 5 * 60 * 1_000L
        const val GONE_WORKER_DISPLAY_MS: Long = 10_000L
        val ERROR_BACKOFF_MS: List<Long> = listOf(5_000L, 10_000L, 20_000L, 30_000L)

        const val LOCKED_AFTER_SEND_MESSAGE: String =
            "Session was locked before the reply arrived; it may have been carried out, look at the list."

        /**
         * Formats envelope errors per design 0130a §5 ("Texts for errors").
         *
         * For connection/timeout failures, [ControlErrorInfo.lastConnectedWallMs] holds the raw
         * epoch millisecond value so UI screens can format the timestamp cleanly for the user.
         */
        fun formatError(
            kind: ControlErrorKind,
            rawMessage: String,
            lastGoodWallMs: Long?,
        ): ControlErrorInfo = when (kind) {
            ControlErrorKind.REFUSED -> ControlErrorInfo(
                kind = kind,
                rawMessage = rawMessage,
                userHeadline = rawMessage,
            )
            ControlErrorKind.AUTH_FAILED -> ControlErrorInfo(
                kind = kind,
                rawMessage = rawMessage,
                userHeadline = "The master does not accept this phone any more. It may have been revoked.",
                userDetail = rawMessage,
            )
            ControlErrorKind.INCOMPATIBLE_VERSION -> ControlErrorInfo(
                kind = kind,
                rawMessage = rawMessage,
                userHeadline = "Update the master or this app",
                userDetail = rawMessage,
            )
            ControlErrorKind.CONNECTION_FAILED, ControlErrorKind.TIMEOUT -> ControlErrorInfo(
                kind = kind,
                rawMessage = rawMessage,
                userHeadline = "No connection",
                userDetail = rawMessage,
                lastConnectedWallMs = lastGoodWallMs,
            )
            ControlErrorKind.INTERNAL -> ControlErrorInfo(
                kind = kind,
                rawMessage = rawMessage,
                userHeadline = "Something went wrong in the app",
                userDetail = rawMessage,
            )
            ControlErrorKind.INVALID_INPUT -> ControlErrorInfo(
                kind = kind,
                rawMessage = rawMessage,
                userHeadline = rawMessage,
            )
            ControlErrorKind.NOT_UNLOCKED -> ControlErrorInfo(
                kind = kind,
                rawMessage = rawMessage,
                userHeadline = "Unlock to continue",
                userDetail = rawMessage,
            )
        }
    }
}
