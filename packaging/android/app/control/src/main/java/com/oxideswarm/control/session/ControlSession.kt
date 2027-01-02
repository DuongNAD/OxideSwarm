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
import com.oxideswarm.control.api.RejectedEnrollment
import com.oxideswarm.control.api.RenameOutcome
import com.oxideswarm.control.api.RevokeOutcome
import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.api.WorkerIdReleased
import com.oxideswarm.control.keys.ClusterStore
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.util.concurrent.atomic.AtomicLong

/**
 * Clock abstraction injected into [ControlSession] so JVM tests move monotonic and wall clocks
 * deterministically (design 0130a §3–§4 & §6).
 */
interface ControlClock {
    /** Monotonic elapsed time since boot in milliseconds (matches `SystemClock.elapsedRealtime()`). */
    fun elapsedRealtimeMs(): Long

    /** Wall-clock Unix time in milliseconds (matches `System.currentTimeMillis()`). */
    fun wallClockMs(): Long
}

/**
 * Default wall + monotonic clock for production; Android callers may wrap
 * `android.os.SystemClock.elapsedRealtime()` when constructing [ControlSession].
 */
class SystemControlClock(
    private val elapsedProvider: () -> Long = { System.nanoTime() / 1_000_000L },
    private val wallProvider: () -> Long = { System.currentTimeMillis() },
) : ControlClock {
    override fun elapsedRealtimeMs(): Long = elapsedProvider()
    override fun wallClockMs(): Long = wallProvider()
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
 */
data class ControlErrorInfo(
    val kind: ControlErrorKind,
    val rawMessage: String,
    val userHeadline: String,
    val userDetail: String? = null,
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
 * Guarantees:
 * - One in-flight control request at a time (`requestMutex`); mutating actions wait for any
 *   running poll and then immediately refresh lists.
 * - Next poll starts 5 s after the previous poll completes; errors back off 5, 10, 20, 30 s with
 *   [refreshNow] waking immediately.
 * - Screen off, > 5 min background (`elapsedRealtime()` check + timer), or manual [lockNow]
 *   immediately calls non-blocking `api.clearSession()`, clears all screen data, and discards
 *   results of any superseded in-flight request.
 * - Handover updates in EITHER a successful reply (`meta.handover`) OR an error (`err.handover`)
 *   are persisted to `cluster.json` immediately.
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
    private val epoch = AtomicLong(0L)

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
        _state.value = next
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
            _state.value = SessionState.NoCluster
            return ControlResult.Err(ControlErrorKind.INVALID_INPUT, "no cluster is paired")
        }
        val myEpoch = epoch.incrementAndGet()
        cancelBackgroundJobs()
        consecutiveErrorCount = 0
        previousWorkerNames = emptySet()
        _state.value = SessionState.Opening(profile)

        val result = try {
            requestMutex.withLock {
                api.unlockSession(
                    lanAddr = profile.lanAddr,
                    p2pTicket = profile.p2pTicket,
                    masterKeyHex = keyMaterial.pinnedMasterKeyHex,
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
                _state.value = SessionState.Open(
                    profile = profile,
                    identity = result.data,
                    connection = ConnectionInfo(),
                    data = null,
                    lastError = null,
                )
                if (isForeground && autoStartPolling) {
                    startPollingLoop(myEpoch)
                }
                result
            }
            is ControlResult.Err -> {
                api.clearSession()
                _state.value = SessionState.Locked(profile, LockReason.INITIAL)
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
        backgroundedAtElapsedMs = null
        consecutiveErrorCount = 0
        previousWorkerNames = emptySet()
        cancelBackgroundJobs()
        api.clearSession()
        val profile = currentProfile()
        _state.value = if (profile != null) {
            SessionState.Locked(profile, reason)
        } else {
            SessionState.NoCluster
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
     * Exposed as `internal`/`public` so tests and screens can await an explicit refresh cleanly.
     */
    suspend fun pollOnce(): Boolean {
        val myEpoch = epoch.get()
        val openBefore = _state.value as? SessionState.Open ?: return false
        return requestMutex.withLock {
            if (epoch.get() != myEpoch) {
                return@withLock false
            }
            val statusRes = api.clusterStatus()
            if (epoch.get() != myEpoch) {
                return@withLock false
            }
            handleHandoverIfPresent(statusRes.handoverUpdate, myEpoch)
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
                    val currentOpen = (_state.value as? SessionState.Open) ?: openBefore
                    val errInfo = formatError(statusRes.kind, statusRes.message, currentOpen.connection.lastGoodWallMs)
                    if (epoch.get() == myEpoch) {
                        _state.value = currentOpen.copy(lastError = errInfo)
                    }
                    false
                }
                is ControlResult.Ok -> {
                    val status = statusRes.data
                    val pendingRes = api.listPendingEnrollments()
                    if (epoch.get() != myEpoch) return@withLock false
                    handleHandoverIfPresent(pendingRes.handoverUpdate, myEpoch)
                    if (epoch.get() != myEpoch) return@withLock false

                    val membersRes = api.listMembers()
                    if (epoch.get() != myEpoch) return@withLock false
                    handleHandoverIfPresent(membersRes.handoverUpdate, myEpoch)
                    if (epoch.get() != myEpoch) return@withLock false

                    val invitesRes = api.listInvites()
                    if (epoch.get() != myEpoch) return@withLock false
                    handleHandoverIfPresent(invitesRes.handoverUpdate, myEpoch)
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
                    val currentOpen = (_state.value as? SessionState.Open) ?: openBefore
                    val prevData = currentOpen.data

                    val currentNames = status.workers.map { it.name }.toSet()
                    val newlyGone = previousWorkerNames
                        .filter { it !in currentNames }
                        .map { GoneWorkerNotice(it, nowElapsed) }
                    previousWorkerNames = currentNames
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
                    val meta = latestMeta(statusRes.meta, pendingRes, membersRes, invitesRes)
                    val nextConn = ConnectionInfo(
                        via = meta?.via ?: currentOpen.connection.via,
                        connectedAddr = meta?.connectedAddr ?: currentOpen.connection.connectedAddr,
                        lastGoodWallMs = nowWall,
                    )
                    if (epoch.get() == myEpoch) {
                        _state.value = currentOpen.copy(
                            connection = nextConn,
                            data = snapshot,
                            lastError = null,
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

    suspend fun approveEnrollment(
        pendingId: String,
        rawPairingCode: String,
        masterFingerprint: String? = null,
    ): ControlResult<ApprovedMember> {
        val code = ControlFormatting.parseSixDigitCode(rawPairingCode)
            ?: return ControlResult.Err(
                ControlErrorKind.INVALID_INPUT,
                "pairing code must contain exactly 6 digits",
            )
        return runMutationAndRefresh { api.approveEnrollment(pendingId, code, masterFingerprint) }
    }

    suspend fun rejectEnrollment(pendingId: String): ControlResult<RejectedEnrollment> =
        runMutationAndRefresh { api.rejectEnrollment(pendingId) }

    suspend fun renameMember(target: String, newName: String): ControlResult<RenameOutcome> =
        runMutationAndRefresh { api.renameMember(target, newName) }

    suspend fun revokeMember(target: String): ControlResult<RevokeOutcome> =
        runMutationAndRefresh { api.revokeMember(target) }

    suspend fun createInvite(
        rolesCsv: String,
        maxUses: Int = 1,
        expiresInSecs: Long,
        requireApproval: Boolean = true,
    ): ControlResult<CreatedInvite> =
        runMutationAndRefresh { api.createInvite(rolesCsv, maxUses, expiresInSecs, requireApproval) }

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
    ): ControlResult<EnrollState> {
        if (parsedInvite.expired) {
            return ControlResult.Err(ControlErrorKind.INVALID_INPUT, "invite has expired")
        }
        val cleanName = deviceName.trim()
        if (cleanName.isEmpty()) {
            return ControlResult.Err(ControlErrorKind.INVALID_INPUT, "device name must not be blank")
        }

        val privateKey: ByteArray = if (existingKeyMaterial != null) {
            existingKeyMaterial.privateKey.copyOf()
        } else {
            val generated = api.generateKeypair()
                ?: return ControlResult.Err(ControlErrorKind.INTERNAL, "failed to generate device keypair")
            try {
                // Save encrypted BEFORE sending the enroll request so a crash after approval
                // never leaves an enrolled member without its private key.
                saveEncryptedKey(generated, parsedInvite.masterKeyHex)
            } catch (e: Exception) {
                generated.fill(0)
                return ControlResult.Err(
                    ControlErrorKind.INTERNAL,
                    "failed to save encrypted key before enrollment: ${e.message ?: e::class.java.simpleName}",
                )
            }
            generated
        }

        return try {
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
    ): ControlResult<EnrollState> {
        val res = api.pollEnroll()
        if (res is ControlResult.Ok && res.data is EnrollState.Enrolled) {
            persistEnrolledCluster(clusterName, res.data, relayUrl)
        }
        return res
    }

    /**
     * Cancels an in-progress enrollment.
     *
     * If approval had already arrived before cancel (`EnrollState.Enrolled`), persists
     * `cluster.json` and preserves the key instead of deleting it! Only calls [deleteEncryptedKey]
     * when the enrollment was actually cancelled/not enrolled.
     */
    suspend fun cancelPairing(
        clusterName: String,
        relayUrl: String? = null,
        deleteEncryptedKey: () -> Unit,
    ): ControlResult<EnrollState> {
        val res = api.cancelEnroll()
        if (res is ControlResult.Ok && res.data is EnrollState.Enrolled) {
            persistEnrolledCluster(clusterName, res.data, relayUrl)
        } else {
            deleteEncryptedKey()
        }
        return res
    }

    /**
     * Removes the paired cluster from this phone (design 0130a §5 "Remove this cluster"):
     * wipes native session, deletes encrypted key + Keystore entry, deletes `cluster.json`, and
     * enters [SessionState.NoCluster].
     */
    fun removeCluster(deleteEncryptedKey: () -> Unit) {
        epoch.incrementAndGet()
        backgroundedAtElapsedMs = null
        consecutiveErrorCount = 0
        previousWorkerNames = emptySet()
        cancelBackgroundJobs()
        api.clearSession()
        deleteEncryptedKey()
        clusterStore.delete()
        _state.value = SessionState.NoCluster
    }

    // =========================================================================
    // Internal helpers
    // =========================================================================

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
        _state.value = SessionState.Locked(profile, LockReason.INITIAL)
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
                return@withLock ControlResult.Err(ControlErrorKind.NOT_UNLOCKED, "session was locked")
            }
            val outcome = op()
            if (epoch.get() != myEpoch) {
                return@withLock ControlResult.Err(ControlErrorKind.NOT_UNLOCKED, "session was locked")
            }
            handleHandoverIfPresent(outcome.handoverUpdate, myEpoch)
            outcome
        }
        if (epoch.get() != myEpoch) {
            return ControlResult.Err(ControlErrorKind.NOT_UNLOCKED, "session was locked")
        }
        if (res is ControlResult.Ok) {
            pollOnce()
        } else if (res is ControlResult.Err && res.kind == ControlErrorKind.NOT_UNLOCKED) {
            lockNow(LockReason.MANUAL)
        }
        return res
    }

    private suspend fun handleHandoverIfPresent(update: HandoverUpdate?, myEpoch: Long) {
        if (update == null) return
        val updated = clusterStore.applyHandover(update) ?: return
        if (epoch.get() != myEpoch) return
        val st = _state.value
        if (st is SessionState.Open) {
            _state.value = st.copy(profile = updated)
        }
        api.updateTarget(updated.lanAddr, updated.p2pTicket, updated.relayUrl)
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

    private fun currentProfile(): ClusterProfile? =
        when (val st = _state.value) {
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

        /**
         * Formats envelope errors per design 0130a §5 ("Texts for errors").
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
                userDetail = if (lastGoodWallMs != null) {
                    "Last connected: $lastGoodWallMs ($rawMessage)"
                } else {
                    rawMessage
                },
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
