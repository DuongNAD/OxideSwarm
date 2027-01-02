package com.oxideswarm.control.api

/**
 * Contract between the Android Control session/UI layer and the native `oxidecontrol` library
 * (design 0130a §4).
 *
 * One method corresponds to each JNI export on `OxideControlBridge`. All network and key
 * operations are `suspend` so callers stay off the main thread; [clearSession] is non-blocking
 * and synchronous so screen-off and lock paths wipe immediately without waiting for any in-flight
 * request.
 */
interface ControlApi {
    suspend fun generateKeypair(): ByteArray?

    suspend fun deriveIdentity(privateKey: ByteArray): ControlResult<DeviceIdentity>

    suspend fun unlockSession(
        lanAddr: String?,
        p2pTicket: String?,
        masterKeyHex: String,
        relayUrl: String?,
        privateKey: ByteArray,
    ): ControlResult<DeviceIdentity>

    /**
     * Immediately drops the active native session and cancels any in-flight request without
     * waiting for network I/O.
     */
    fun clearSession(): Boolean

    suspend fun resetConnection(): ControlResult<Boolean>

    suspend fun updateTarget(
        lanAddr: String?,
        p2pTicket: String?,
        relayUrl: String?,
    ): ControlResult<Boolean>

    suspend fun clusterStatus(): ControlResult<ClusterStatus>

    suspend fun listWorkers(): ControlResult<List<WorkerSummary>>

    suspend fun cancelTask(taskId: String): ControlResult<CancelTaskOutcome>

    suspend fun createInvite(
        rolesCsv: String,
        maxUses: Int,
        expiresInSecs: Long,
        requireApproval: Boolean,
    ): ControlResult<CreatedInvite>

    suspend fun listInvites(): ControlResult<List<InviteSummary>>

    suspend fun revokeInvite(inviteId: String): ControlResult<InviteRevoked>

    suspend fun listPendingEnrollments(): ControlResult<List<PendingEnrollment>>

    suspend fun approveEnrollment(
        pendingId: String,
        pairingCode: String,
        masterFingerprint: String? = null,
    ): ControlResult<ApprovedMember>

    suspend fun rejectEnrollment(pendingId: String): ControlResult<RejectedEnrollment>

    suspend fun listMembers(): ControlResult<List<MemberItem>>

    suspend fun revokeMember(target: String): ControlResult<RevokeOutcome>

    suspend fun renameMember(target: String, newName: String): ControlResult<RenameOutcome>

    suspend fun releaseWorkerId(workerId: String): ControlResult<WorkerIdReleased>

    suspend fun parseInvite(inviteToken: String): ControlResult<ParsedInvite>

    suspend fun startEnroll(
        inviteToken: String,
        privateKey: ByteArray,
        deviceName: String,
        os: String = "android",
        arch: String = "aarch64",
        relayUrl: String? = null,
    ): ControlResult<EnrollState>

    suspend fun pollEnroll(): ControlResult<EnrollState>

    suspend fun cancelEnroll(): ControlResult<EnrollState>
}
