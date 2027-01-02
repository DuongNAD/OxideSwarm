package com.oxideswarm.control.api

import kotlinx.coroutines.CompletableDeferred
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicInteger

/**
 * In-memory fake implementation of [ControlApi] for JVM session and UI tests (design 0130a §4).
 *
 * Supports deterministic scripted results, an optional barrier on [clusterStatus] to test
 * concurrent-poll exclusion and wipe-during-in-flight-request, and full call recording.
 */
class FakeControlApi : ControlApi {
    val calls: MutableList<String> = CopyOnWriteArrayList()

    @Volatile
    var unlocked: Boolean = false
        private set

    @Volatile
    var lastTargetLanAddr: String? = null

    @Volatile
    var lastTargetP2pTicket: String? = null

    @Volatile
    var lastTargetRelayUrl: String? = null

    @Volatile
    var lastUnlockedMasterKeyHex: String? = null

    val clearSessionCount = AtomicInteger(0)
    val resetConnectionCount = AtomicInteger(0)
    val activeClusterStatusCalls = AtomicInteger(0)
    val maxConcurrentClusterStatusCalls = AtomicInteger(0)

    var generatedKeypair: ByteArray = ByteArray(32) { (it + 1).toByte() }
    var identity: DeviceIdentity = DeviceIdentity(
        publicKeyHex = "11".repeat(32),
        memberId = "0123456789abcdef",
        fingerprint = "1111-2222-3333-4444",
    )
    var defaultMeta: ControlCallMeta = ControlCallMeta(
        via = ConnectionVia.LAN,
        connectedAddr = "192.0.2.10:8088",
    )

    var clusterStatusHandler: (suspend () -> ControlResult<ClusterStatus>)? = null
    var listPendingHandler: (suspend () -> ControlResult<List<PendingEnrollment>>)? = null
    var listMembersHandler: (suspend () -> ControlResult<List<MemberItem>>)? = null
    var listInvitesHandler: (suspend () -> ControlResult<List<InviteSummary>>)? = null
    var approveHandler: (suspend (String, String, String?) -> ControlResult<ApprovedMember>)? = null
    var rejectHandler: (suspend (String) -> ControlResult<RejectedEnrollment>)? = null
    var revokeMemberHandler: (suspend (String) -> ControlResult<RevokeOutcome>)? = null
    var renameMemberHandler: (suspend (String, String) -> ControlResult<RenameOutcome>)? = null
    var createInviteHandler: (suspend (String, Int, Long, Boolean) -> ControlResult<CreatedInvite>)? = null
    var revokeInviteHandler: (suspend (String) -> ControlResult<InviteRevoked>)? = null
    var cancelTaskHandler: (suspend (String) -> ControlResult<CancelTaskOutcome>)? = null
    var releaseWorkerIdHandler: (suspend (String) -> ControlResult<WorkerIdReleased>)? = null
    var parseInviteHandler: (suspend (String) -> ControlResult<ParsedInvite>)? = null
    var startEnrollHandler: (suspend (String, ByteArray, String, String, String, String?) -> ControlResult<EnrollState>)? = null
    var pollEnrollHandler: (suspend () -> ControlResult<EnrollState>)? = null
    var cancelEnrollHandler: (suspend () -> ControlResult<EnrollState>)? = null

    /**
     * Optional barrier for tests: when set, [clusterStatus] signals [onEnterClusterStatus] and
     * suspends until [releaseClusterStatus] completes (or [clearSession] cancels it with
     * [ControlErrorKind.NOT_UNLOCKED]).
     */
    @Volatile
    var onEnterClusterStatus: CompletableDeferred<Unit>? = null

    @Volatile
    var releaseClusterStatus: CompletableDeferred<Unit>? = null

    var sampleStatus: ClusterStatus = ClusterStatus(
        totalTasks = 3,
        pendingTasks = 1,
        runningTasks = 1,
        completedTasks = 1,
        failedTasks = 0,
        cancelledTasks = 0,
        activeBytes = 1024,
        maxActiveBytes = 64L * 1024L * 1024L,
        workers = listOf(
            WorkerSummary(
                name = "desktop-1",
                cpuCores = 8,
                ramMb = 16384,
                hasGpu = true,
                isSimulatedGpu = false,
                gpuDeviceName = "RTX 4070",
                vramMb = 12288,
                hasCuda = true,
                tags = listOf("zone:lab"),
            ),
        ),
    )

    var samplePending: List<PendingEnrollment> = emptyList()
    var sampleMembers: List<MemberItem> = listOf(
        MemberItem(
            id = identity.memberId,
            name = "owner-phone",
            publicKeyHex = identity.publicKeyHex,
            fingerprint = identity.fingerprint,
            roles = listOf("admin", "client"),
            enrolledAt = 1_767_225_600L,
            lastSeen = 1_767_225_700L,
        ),
    )
    var sampleInvites: List<InviteSummary> = emptyList()

    private suspend fun <T> requireUnlocked(block: suspend () -> ControlResult<T>): ControlResult<T> {
        if (!unlocked) {
            return ControlResult.Err(
                kind = ControlErrorKind.NOT_UNLOCKED,
                message = "control session is locked; unlock with device key first",
            )
        }
        return block()
    }

    override suspend fun generateKeypair(): ByteArray {
        calls.add("generateKeypair")
        return generatedKeypair.copyOf()
    }

    override suspend fun deriveIdentity(privateKey: ByteArray): ControlResult<DeviceIdentity> {
        calls.add("deriveIdentity")
        return if (privateKey.size == 32) {
            ControlResult.Ok(identity)
        } else {
            ControlResult.Err(ControlErrorKind.INVALID_INPUT, "private key must be 32 bytes")
        }
    }

    override suspend fun unlockSession(
        lanAddr: String?,
        p2pTicket: String?,
        masterKeyHex: String,
        relayUrl: String?,
        privateKey: ByteArray,
    ): ControlResult<DeviceIdentity> {
        calls.add("unlockSession")
        if (privateKey.size != 32) {
            return ControlResult.Err(ControlErrorKind.INVALID_INPUT, "private key must be 32 bytes")
        }
        unlocked = true
        lastTargetLanAddr = lanAddr
        lastTargetP2pTicket = p2pTicket
        lastTargetRelayUrl = relayUrl
        lastUnlockedMasterKeyHex = masterKeyHex
        return ControlResult.Ok(identity)
    }

    override fun clearSession(): Boolean {
        calls.add("clearSession")
        unlocked = false
        clearSessionCount.incrementAndGet()
        releaseClusterStatus?.complete(Unit)
        return true
    }

    override suspend fun resetConnection(): ControlResult<Boolean> {
        calls.add("resetConnection")
        resetConnectionCount.incrementAndGet()
        return ControlResult.Ok(true)
    }

    override suspend fun updateTarget(
        lanAddr: String?,
        p2pTicket: String?,
        relayUrl: String?,
    ): ControlResult<Boolean> {
        calls.add("updateTarget")
        return requireUnlocked {
            lastTargetLanAddr = lanAddr
            lastTargetP2pTicket = p2pTicket
            lastTargetRelayUrl = relayUrl
            ControlResult.Ok(true)
        }
    }

    override suspend fun clusterStatus(): ControlResult<ClusterStatus> {
        calls.add("clusterStatus")
        val concurrent = activeClusterStatusCalls.incrementAndGet()
        maxConcurrentClusterStatusCalls.accumulateAndGet(concurrent, ::maxOf)
        try {
            onEnterClusterStatus?.complete(Unit)
            releaseClusterStatus?.await()
            if (!unlocked) {
                return ControlResult.Err(
                    ControlErrorKind.NOT_UNLOCKED,
                    "control session is locked; unlock with device key first",
                )
            }
            return clusterStatusHandler?.invoke() ?: ControlResult.Ok(sampleStatus, defaultMeta)
        } finally {
            activeClusterStatusCalls.decrementAndGet()
        }
    }

    override suspend fun listWorkers(): ControlResult<List<WorkerSummary>> {
        calls.add("listWorkers")
        return requireUnlocked { ControlResult.Ok(sampleStatus.workers, defaultMeta) }
    }

    override suspend fun cancelTask(taskId: String): ControlResult<CancelTaskOutcome> {
        calls.add("cancelTask:$taskId")
        return requireUnlocked {
            cancelTaskHandler?.invoke(taskId)
                ?: ControlResult.Ok(CancelTaskOutcome(taskId, true), defaultMeta)
        }
    }

    override suspend fun createInvite(
        rolesCsv: String,
        maxUses: Int,
        expiresInSecs: Long,
        requireApproval: Boolean,
    ): ControlResult<CreatedInvite> {
        calls.add("createInvite:$rolesCsv")
        return requireUnlocked {
            createInviteHandler?.invoke(rolesCsv, maxUses, expiresInSecs, requireApproval)
                ?: ControlResult.Ok(
                    CreatedInvite(
                        inviteId = "0102030405060708",
                        inviteToken = "oxs1-invite:FAKE",
                        roles = rolesCsv.split(",").map { it.trim() }.filter { it.isNotEmpty() },
                        maxUses = maxUses,
                        expiresAt = 1_767_229_200L,
                        requireApproval = requireApproval,
                        masterKeyHex = lastUnlockedMasterKeyHex ?: "22".repeat(32),
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        p2pTicket = lastTargetP2pTicket,
                    ),
                    defaultMeta,
                )
        }
    }

    override suspend fun listInvites(): ControlResult<List<InviteSummary>> {
        calls.add("listInvites")
        return requireUnlocked {
            listInvitesHandler?.invoke() ?: ControlResult.Ok(sampleInvites, defaultMeta)
        }
    }

    override suspend fun revokeInvite(inviteId: String): ControlResult<InviteRevoked> {
        calls.add("revokeInvite:$inviteId")
        return requireUnlocked {
            revokeInviteHandler?.invoke(inviteId)
                ?: ControlResult.Ok(InviteRevoked(inviteId), defaultMeta)
        }
    }

    override suspend fun listPendingEnrollments(): ControlResult<List<PendingEnrollment>> {
        calls.add("listPendingEnrollments")
        return requireUnlocked {
            listPendingHandler?.invoke() ?: ControlResult.Ok(samplePending, defaultMeta)
        }
    }

    override suspend fun approveEnrollment(
        pendingId: String,
        pairingCode: String,
        masterFingerprint: String?,
    ): ControlResult<ApprovedMember> {
        calls.add("approveEnrollment:$pendingId")
        return requireUnlocked {
            approveHandler?.invoke(pendingId, pairingCode, masterFingerprint)
                ?: ControlResult.Ok(
                    ApprovedMember(pendingId, "fedcba9876543210", "new-device", listOf("worker")),
                    defaultMeta,
                )
        }
    }

    override suspend fun rejectEnrollment(pendingId: String): ControlResult<RejectedEnrollment> {
        calls.add("rejectEnrollment:$pendingId")
        return requireUnlocked {
            rejectHandler?.invoke(pendingId)
                ?: ControlResult.Ok(RejectedEnrollment(pendingId), defaultMeta)
        }
    }

    override suspend fun listMembers(): ControlResult<List<MemberItem>> {
        calls.add("listMembers")
        return requireUnlocked {
            listMembersHandler?.invoke() ?: ControlResult.Ok(sampleMembers, defaultMeta)
        }
    }

    override suspend fun revokeMember(target: String): ControlResult<RevokeOutcome> {
        calls.add("revokeMember:$target")
        return requireUnlocked {
            revokeMemberHandler?.invoke(target)
                ?: ControlResult.Ok(RevokeOutcome(target, 1), defaultMeta)
        }
    }

    override suspend fun renameMember(target: String, newName: String): ControlResult<RenameOutcome> {
        calls.add("renameMember:$target")
        return requireUnlocked {
            renameMemberHandler?.invoke(target, newName)
                ?: ControlResult.Ok(RenameOutcome(target, newName), defaultMeta)
        }
    }

    override suspend fun releaseWorkerId(workerId: String): ControlResult<WorkerIdReleased> {
        calls.add("releaseWorkerId:$workerId")
        return requireUnlocked {
            releaseWorkerIdHandler?.invoke(workerId)
                ?: ControlResult.Ok(WorkerIdReleased(workerId), defaultMeta)
        }
    }

    override suspend fun parseInvite(inviteToken: String): ControlResult<ParsedInvite> {
        calls.add("parseInvite")
        return parseInviteHandler?.invoke(inviteToken)
            ?: ControlResult.Ok(
                ParsedInvite(
                    master = "192.0.2.10:8088",
                    hasTicket = true,
                    masterKeyHex = "22".repeat(32),
                    masterFingerprint = "aaaa-bbbb-cccc-dddd",
                    inviteId = "0102030405060708",
                    expiresAt = 1_767_229_200L,
                    expired = false,
                    roles = listOf("admin"),
                    requireApproval = true,
                ),
            )
    }

    override suspend fun startEnroll(
        inviteToken: String,
        privateKey: ByteArray,
        deviceName: String,
        os: String,
        arch: String,
        relayUrl: String?,
    ): ControlResult<EnrollState> {
        calls.add("startEnroll:$deviceName")
        return startEnrollHandler?.invoke(inviteToken, privateKey, deviceName, os, arch, relayUrl)
            ?: ControlResult.Ok(EnrollState.Connecting)
    }

    override suspend fun pollEnroll(): ControlResult<EnrollState> {
        calls.add("pollEnroll")
        return pollEnrollHandler?.invoke() ?: ControlResult.Ok(EnrollState.Idle)
    }

    override suspend fun cancelEnroll(): ControlResult<EnrollState> {
        calls.add("cancelEnroll")
        return cancelEnrollHandler?.invoke() ?: ControlResult.Ok(EnrollState.Cancelled)
    }
}
