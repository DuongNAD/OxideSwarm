package com.oxideswarm.control.api

/**
 * Public identity derived from this phone's 32-byte X25519 private key.
 */
data class DeviceIdentity(
    val publicKeyHex: String,
    val memberId: String,
    val fingerprint: String,
)

/**
 * Snapshot of one worker node reported by the master.
 */
data class WorkerSummary(
    val name: String,
    val cpuCores: Int,
    val ramMb: Long,
    val hasGpu: Boolean,
    val isSimulatedGpu: Boolean,
    val gpuDeviceName: String? = null,
    val vramMb: Long? = null,
    val hasCuda: Boolean = false,
    val hasBlender: Boolean = false,
    val blenderVersion: String? = null,
    val tags: List<String> = emptyList(),
    val mobileOsVersion: String? = null,
    val mobileSocModel: String? = null,
    val mobileBatteryPct: Int? = null,
    val mobileIsCharging: Boolean? = null,
    val mobileThermalThrottled: Boolean? = null,
)

/**
 * Cluster-wide task counts and connected workers snapshot.
 */
data class ClusterStatus(
    val totalTasks: Int,
    val pendingTasks: Int,
    val runningTasks: Int,
    val completedTasks: Int,
    val failedTasks: Int,
    val cancelledTasks: Int,
    val activeBytes: Long,
    val maxActiveBytes: Long,
    val workers: List<WorkerSummary>,
)

data class CancelTaskOutcome(
    val taskId: String,
    val cancelled: Boolean,
)

data class CreatedInvite(
    val inviteId: String,
    val inviteToken: String,
    val roles: List<String>,
    val maxUses: Int,
    val expiresAt: Long,
    val requireApproval: Boolean,
    val masterKeyHex: String,
    val masterFingerprint: String,
    val p2pTicket: String? = null,
)

data class InviteSummary(
    val inviteId: String,
    val roles: List<String>,
    val usesRemaining: Int,
    val maxUses: Int,
    val expiresAt: Long,
    val requireApproval: Boolean,
    val revoked: Boolean,
)

data class InviteRevoked(
    val inviteId: String,
)

data class PendingEnrollment(
    val pendingId: String,
    val memberId: String,
    val publicKeyHex: String,
    val fingerprint: String,
    val name: String,
    val os: String,
    val arch: String,
    val roles: List<String>,
    val inviteId: String,
    val masterFingerprint: String,
    val remoteAddr: String,
    val requestedAt: Long,
    val expiresAt: Long,
) {
    val grantsAdmin: Boolean
        get() = roles.any { it.equals("admin", ignoreCase = true) }
}

data class ApprovedMember(
    val pendingId: String,
    val memberId: String,
    val name: String,
    val roles: List<String>,
)

data class RejectedEnrollment(
    val pendingId: String,
)

data class MemberItem(
    val id: String,
    val name: String,
    val publicKeyHex: String,
    val fingerprint: String,
    val roles: List<String>,
    val enrolledAt: Long? = null,
    val lastSeen: Long? = null,
    val viaInvite: String? = null,
)

data class RevokeOutcome(
    val memberId: String,
    val disconnectedSessions: Int,
)

data class RenameOutcome(
    val memberId: String,
    val name: String,
)

data class WorkerIdReleased(
    val workerId: String,
)

/**
 * Preview returned by `parseInvite` before creating keys or connecting to the master.
 */
data class ParsedInvite(
    val master: String? = null,
    val hasTicket: Boolean = false,
    val masterKeyHex: String,
    val masterFingerprint: String,
    val inviteId: String,
    val expiresAt: Long,
    val expired: Boolean,
    val roles: List<String>,
    val requireApproval: Boolean,
) {
    val grantsAdmin: Boolean
        get() = roles.any { it.equals("admin", ignoreCase = true) }
}

/**
 * State of an in-progress pairing / enrollment flow (`startEnroll` / `pollEnroll` / `cancelEnroll`).
 */
sealed class EnrollState {
    object Idle : EnrollState()
    object Connecting : EnrollState()
    data class Pending(
        val pendingId: String,
        val pairingCode: String,
        val masterFingerprint: String,
        val via: ConnectionVia,
        val connectedAddr: String,
    ) : EnrollState()

    data class Enrolled(
        val memberId: String,
        val roles: List<String>,
        val masterKeyHex: String,
        val masterFingerprint: String,
        val lanAddr: String? = null,
        val p2pTicket: String? = null,
        val via: ConnectionVia,
    ) : EnrollState()

    data class Failed(
        val errorKind: ControlErrorKind,
        val message: String,
    ) : EnrollState()

    object Cancelled : EnrollState()
}

/**
 * Mutable cluster address metadata stored in `noBackupFilesDir/cluster.json` (design 0130a §2).
 *
 * The pinned master public key is intentionally NOT stored here — it lives exclusively inside
 * the Keystore-encrypted `owner_key.bin`.
 */
data class ClusterProfile(
    val name: String,
    val lanAddr: String? = null,
    val p2pTicket: String? = null,
    val relayUrl: String? = null,
    val memberId: String,
    val pairedAtEpochSec: Long,
)

/**
 * In-memory decrypted key material obtained from `KeyVault` after biometric/PIN unlock.
 * Always call [wipe] immediately after passing [privateKey] to native unlock or on lock/error.
 */
class UnlockedKeyMaterial(
    val privateKey: ByteArray,
    val pinnedMasterKeyHex: String,
) {
    fun wipe() {
        privateKey.fill(0)
    }
}

/**
 * Aggregated cluster data held by `ControlSession` while the session is open.
 */
data class ControlDataSnapshot(
    val status: ClusterStatus,
    val pending: List<PendingEnrollment>,
    val members: List<MemberItem>,
    val invites: List<InviteSummary>,
    val updatedAtWallMs: Long,
)

/**
 * Pure-Kotlin 6-digit pairing-code parser and untrusted remote-text sanitizer (design 0130a §5–§6).
 */
object ControlFormatting {
    const val MAX_REMOTE_TEXT_CHARS: Int = 64

    /**
     * Extracts an exact 6-digit pairing code from user input or pasted text.
     *
     * Spaces and hyphens are ignored (e.g. `"123 456"` or `"123-456"` -> `"123456"`).
     * Any other character or a digit count other than 6 returns `null`.
     */
    fun parseSixDigitCode(raw: String): String? {
        val sb = StringBuilder(6)
        for (ch in raw) {
            when {
                ch in '0'..'9' -> sb.append(ch)
                ch.isWhitespace() || ch == '-' -> continue
                else -> return null
            }
        }
        return if (sb.length == 6) sb.toString() else null
    }

    /**
     * Strips control characters and caps untrusted remote names/OS labels to plain text of at most
     * [maxChars] characters (design 0130a §5).
     */
    fun sanitizeRemoteText(raw: String, maxChars: Int = MAX_REMOTE_TEXT_CHARS): String {
        val cleaned = buildString(raw.length) {
            var prevSpace = true
            for (ch in raw) {
                val out = if (ch.isISOControl() || ch == '\u200B' || ch == '\uFEFF') ' ' else ch
                if (out.isWhitespace()) {
                    if (!prevSpace) {
                        append(' ')
                        prevSpace = true
                    }
                } else {
                    append(out)
                    prevSpace = false
                }
            }
        }.trim()
        return if (cleaned.length <= maxChars) cleaned else cleaned.substring(0, maxChars)
    }
}
