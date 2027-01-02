package com.oxideswarm.control.bridge

import com.oxideswarm.control.api.ApprovedMember
import com.oxideswarm.control.api.CancelTaskOutcome
import com.oxideswarm.control.api.ClusterStatus
import com.oxideswarm.control.api.ControlApi
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.CreatedInvite
import com.oxideswarm.control.api.DeviceIdentity
import com.oxideswarm.control.api.EnrollState
import com.oxideswarm.control.api.InviteRevoked
import com.oxideswarm.control.api.InviteSummary
import com.oxideswarm.control.api.MemberItem
import com.oxideswarm.control.api.ParsedInvite
import com.oxideswarm.control.api.PendingEnrollment
import com.oxideswarm.control.api.RejectedEnrollment
import com.oxideswarm.control.api.RenameOutcome
import com.oxideswarm.control.api.RevokeOutcome
import com.oxideswarm.control.api.WorkerIdReleased
import com.oxideswarm.control.api.WorkerSummary
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Internal indirection over [OxideControlBridge] so [JniControlApi] can also be tested on the JVM
 * without loading `liboxidecontrol.so`.
 */
internal interface NativeControlBindings {
    fun generateKeypair(): ByteArray?
    fun deriveIdentity(privateKeyBytes: ByteArray): String?
    fun unlockSession(
        lanAddr: String?,
        p2pTicket: String?,
        masterKeyHex: String,
        relayUrl: String?,
        privateKeyBytes: ByteArray,
    ): String?

    fun clearSession(): Boolean
    fun resetConnection(): String?
    fun updateTarget(lanAddr: String?, p2pTicket: String?, relayUrl: String?): String?
    fun clusterStatus(): String?
    fun listWorkers(): String?
    fun cancelTask(taskId: String): String?
    fun createInvite(
        rolesCsv: String,
        maxUses: Int,
        expiresInSecs: Long,
        requireApproval: Boolean,
    ): String?

    fun listInvites(): String?
    fun revokeInvite(inviteId: String): String?
    fun listPendingEnrollments(): String?
    fun approveEnrollment(pendingId: String, pairingCode: String, masterFingerprint: String?): String?
    fun rejectEnrollment(pendingId: String): String?
    fun listMembers(): String?
    fun revokeMember(target: String): String?
    fun renameMember(target: String, newName: String): String?
    fun releaseWorkerId(workerId: String): String?
    fun parseInvite(inviteToken: String): String?
    fun startEnroll(
        inviteToken: String,
        privateKeyBytes: ByteArray,
        deviceName: String,
        os: String?,
        arch: String?,
        relayUrl: String?,
    ): String?

    fun pollEnroll(): String?
    fun cancelEnroll(): String?
}

internal object OxideNativeControlBindings : NativeControlBindings {
    override fun generateKeypair(): ByteArray? = OxideControlBridge.nativeGenerateKeypair()
    override fun deriveIdentity(privateKeyBytes: ByteArray): String? =
        OxideControlBridge.nativeDeriveIdentity(privateKeyBytes)

    override fun unlockSession(
        lanAddr: String?,
        p2pTicket: String?,
        masterKeyHex: String,
        relayUrl: String?,
        privateKeyBytes: ByteArray,
    ): String? = OxideControlBridge.nativeUnlockSession(
        lanAddr,
        p2pTicket,
        masterKeyHex,
        relayUrl,
        privateKeyBytes,
    )

    override fun clearSession(): Boolean = OxideControlBridge.nativeClearSession()
    override fun resetConnection(): String? = OxideControlBridge.nativeResetConnection()
    override fun updateTarget(lanAddr: String?, p2pTicket: String?, relayUrl: String?): String? =
        OxideControlBridge.nativeUpdateTarget(lanAddr, p2pTicket, relayUrl)

    override fun clusterStatus(): String? = OxideControlBridge.nativeClusterStatus()
    override fun listWorkers(): String? = OxideControlBridge.nativeListWorkers()
    override fun cancelTask(taskId: String): String? = OxideControlBridge.nativeCancelTask(taskId)
    override fun createInvite(
        rolesCsv: String,
        maxUses: Int,
        expiresInSecs: Long,
        requireApproval: Boolean,
    ): String? = OxideControlBridge.nativeCreateInvite(rolesCsv, maxUses, expiresInSecs, requireApproval)

    override fun listInvites(): String? = OxideControlBridge.nativeListInvites()
    override fun revokeInvite(inviteId: String): String? = OxideControlBridge.nativeRevokeInvite(inviteId)
    override fun listPendingEnrollments(): String? = OxideControlBridge.nativeListPendingEnrollments()
    override fun approveEnrollment(
        pendingId: String,
        pairingCode: String,
        masterFingerprint: String?,
    ): String? = OxideControlBridge.nativeApproveEnrollment(pendingId, pairingCode, masterFingerprint)

    override fun rejectEnrollment(pendingId: String): String? =
        OxideControlBridge.nativeRejectEnrollment(pendingId)

    override fun listMembers(): String? = OxideControlBridge.nativeListMembers()
    override fun revokeMember(target: String): String? = OxideControlBridge.nativeRevokeMember(target)
    override fun renameMember(target: String, newName: String): String? =
        OxideControlBridge.nativeRenameMember(target, newName)

    override fun releaseWorkerId(workerId: String): String? =
        OxideControlBridge.nativeReleaseWorkerId(workerId)

    override fun parseInvite(inviteToken: String): String? =
        OxideControlBridge.nativeParseInvite(inviteToken)

    override fun startEnroll(
        inviteToken: String,
        privateKeyBytes: ByteArray,
        deviceName: String,
        os: String?,
        arch: String?,
        relayUrl: String?,
    ): String? = OxideControlBridge.nativeStartEnroll(
        inviteToken,
        privateKeyBytes,
        deviceName,
        os,
        arch,
        relayUrl,
    )

    override fun pollEnroll(): String? = OxideControlBridge.nativePollEnroll()
    override fun cancelEnroll(): String? = OxideControlBridge.nativeCancelEnroll()
}

/**
 * Production [ControlApi] backed by `liboxidecontrol.so` via [OxideControlBridge] and
 * [EnvelopeParser] (design 0130a §4).
 *
 * Every network/JNI call runs on [ioDispatcher] (`Dispatchers.IO`). Every temporary private-key
 * copy passed across JNI is zeroed immediately in `finally`.
 */
class JniControlApi internal constructor(
    private val native: NativeControlBindings,
    private val ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
) : ControlApi {
    constructor(ioDispatcher: CoroutineDispatcher = Dispatchers.IO) : this(
        OxideNativeControlBindings,
        ioDispatcher,
    )

    override suspend fun generateKeypair(): ByteArray? = withContext(ioDispatcher) {
        native.generateKeypair()
    }

    override suspend fun deriveIdentity(privateKey: ByteArray): ControlResult<DeviceIdentity> =
        withContext(ioDispatcher) {
            val copy = privateKey.copyOf()
            try {
                EnvelopeParser.parseIdentity(native.deriveIdentity(copy))
            } finally {
                copy.fill(0)
            }
        }

    override suspend fun unlockSession(
        lanAddr: String?,
        p2pTicket: String?,
        masterKeyHex: String,
        relayUrl: String?,
        privateKey: ByteArray,
    ): ControlResult<DeviceIdentity> = withContext(ioDispatcher) {
        val copy = privateKey.copyOf()
        try {
            EnvelopeParser.parseIdentity(
                native.unlockSession(lanAddr, p2pTicket, masterKeyHex, relayUrl, copy),
            )
        } finally {
            copy.fill(0)
        }
    }

    override fun clearSession(): Boolean = native.clearSession()

    override suspend fun resetConnection(): ControlResult<Boolean> = withContext(ioDispatcher) {
        EnvelopeParser.parseResetConnection(native.resetConnection())
    }

    override suspend fun updateTarget(
        lanAddr: String?,
        p2pTicket: String?,
        relayUrl: String?,
    ): ControlResult<Boolean> = withContext(ioDispatcher) {
        EnvelopeParser.parseUpdateTarget(native.updateTarget(lanAddr, p2pTicket, relayUrl))
    }

    override suspend fun clusterStatus(): ControlResult<ClusterStatus> = withContext(ioDispatcher) {
        EnvelopeParser.parseClusterStatus(native.clusterStatus())
    }

    override suspend fun listWorkers(): ControlResult<List<WorkerSummary>> = withContext(ioDispatcher) {
        EnvelopeParser.parseWorkersList(native.listWorkers())
    }

    override suspend fun cancelTask(taskId: String): ControlResult<CancelTaskOutcome> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseCancelTask(native.cancelTask(taskId))
        }

    override suspend fun createInvite(
        rolesCsv: String,
        maxUses: Int,
        expiresInSecs: Long,
        requireApproval: Boolean,
    ): ControlResult<CreatedInvite> = withContext(ioDispatcher) {
        EnvelopeParser.parseCreatedInvite(
            native.createInvite(rolesCsv, maxUses, expiresInSecs, requireApproval),
        )
    }

    override suspend fun listInvites(): ControlResult<List<InviteSummary>> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseInvitesList(native.listInvites())
        }

    override suspend fun revokeInvite(inviteId: String): ControlResult<InviteRevoked> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseInviteRevoked(native.revokeInvite(inviteId))
        }

    override suspend fun listPendingEnrollments(): ControlResult<List<PendingEnrollment>> =
        withContext(ioDispatcher) {
            EnvelopeParser.parsePendingEnrollments(native.listPendingEnrollments())
        }

    override suspend fun approveEnrollment(
        pendingId: String,
        pairingCode: String,
        masterFingerprint: String?,
    ): ControlResult<ApprovedMember> = withContext(ioDispatcher) {
        EnvelopeParser.parseApprovedMember(
            native.approveEnrollment(pendingId, pairingCode, masterFingerprint),
        )
    }

    override suspend fun rejectEnrollment(pendingId: String): ControlResult<RejectedEnrollment> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseRejectedEnrollment(native.rejectEnrollment(pendingId))
        }

    override suspend fun listMembers(): ControlResult<List<MemberItem>> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseMembersList(native.listMembers())
        }

    override suspend fun revokeMember(target: String): ControlResult<RevokeOutcome> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseRevokeOutcome(native.revokeMember(target))
        }

    override suspend fun renameMember(target: String, newName: String): ControlResult<RenameOutcome> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseRenameOutcome(native.renameMember(target, newName))
        }

    override suspend fun releaseWorkerId(workerId: String): ControlResult<WorkerIdReleased> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseWorkerIdReleased(native.releaseWorkerId(workerId))
        }

    override suspend fun parseInvite(inviteToken: String): ControlResult<ParsedInvite> =
        withContext(ioDispatcher) {
            EnvelopeParser.parseParsedInvite(native.parseInvite(inviteToken))
        }

    override suspend fun startEnroll(
        inviteToken: String,
        privateKey: ByteArray,
        deviceName: String,
        os: String,
        arch: String,
        relayUrl: String?,
    ): ControlResult<EnrollState> = withContext(ioDispatcher) {
        val copy = privateKey.copyOf()
        try {
            EnvelopeParser.parseEnrollState(
                native.startEnroll(inviteToken, copy, deviceName, os, arch, relayUrl),
            )
        } finally {
            copy.fill(0)
        }
    }

    override suspend fun pollEnroll(): ControlResult<EnrollState> = withContext(ioDispatcher) {
        EnvelopeParser.parseEnrollState(native.pollEnroll())
    }

    override suspend fun cancelEnroll(): ControlResult<EnrollState> = withContext(ioDispatcher) {
        EnvelopeParser.parseEnrollState(native.cancelEnroll())
    }
}
