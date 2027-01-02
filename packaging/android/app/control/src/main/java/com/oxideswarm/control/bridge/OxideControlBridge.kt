package com.oxideswarm.control.bridge

/**
 * Low-level JNI bindings for `liboxidecontrol.so` (`crates/control_bridge`, design 0130a §4).
 *
 * Screens and ViewModels must never call this object directly — go through `ControlSession` and
 * `ControlApi`. Every JSON-returning function returns a structured `{ "ok": true/false, ... }`
 * envelope parsed by [EnvelopeParser].
 */
object OxideControlBridge {
    init {
        System.loadLibrary("oxidecontrol")
    }

    @JvmStatic
    external fun nativeGenerateKeypair(): ByteArray?

    @JvmStatic
    external fun nativeDeriveIdentity(privateKeyBytes: ByteArray): String?

    @JvmStatic
    external fun nativeUnlockSession(
        lanAddr: String?,
        p2pTicket: String?,
        masterKeyHex: String,
        relayUrl: String?,
        privateKeyBytes: ByteArray,
    ): String?

    @JvmStatic
    external fun nativeClearSession(): Boolean

    @JvmStatic
    external fun nativeResetConnection(): String?

    @JvmStatic
    external fun nativeUpdateTarget(
        lanAddr: String?,
        p2pTicket: String?,
        relayUrl: String?,
    ): String?

    @JvmStatic
    external fun nativeClusterStatus(): String?

    @JvmStatic
    external fun nativeListWorkers(): String?

    @JvmStatic
    external fun nativeCancelTask(taskId: String): String?

    @JvmStatic
    external fun nativeCreateInvite(
        rolesCsv: String,
        maxUses: Int,
        expiresInSecs: Long,
        requireApproval: Boolean,
    ): String?

    @JvmStatic
    external fun nativeListInvites(): String?

    @JvmStatic
    external fun nativeRevokeInvite(inviteId: String): String?

    @JvmStatic
    external fun nativeListPendingEnrollments(): String?

    @JvmStatic
    external fun nativeApproveEnrollment(
        pendingId: String,
        pairingCode: String,
        masterFingerprint: String?,
    ): String?

    @JvmStatic
    external fun nativeRejectEnrollment(pendingId: String): String?

    @JvmStatic
    external fun nativeListMembers(): String?

    @JvmStatic
    external fun nativeRevokeMember(target: String): String?

    @JvmStatic
    external fun nativeRenameMember(target: String, newName: String): String?

    @JvmStatic
    external fun nativeReleaseWorkerId(workerId: String): String?

    @JvmStatic
    external fun nativeParseInvite(inviteToken: String): String?

    @JvmStatic
    external fun nativeStartEnroll(
        inviteToken: String,
        privateKeyBytes: ByteArray,
        deviceName: String,
        os: String?,
        arch: String?,
        relayUrl: String?,
    ): String?

    @JvmStatic
    external fun nativePollEnroll(): String?

    @JvmStatic
    external fun nativeCancelEnroll(): String?
}
