package com.oxideswarm.control.ui

import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.EnrollState
import com.oxideswarm.control.api.ParsedInvite
import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.session.ControlSession
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.concurrent.atomic.AtomicLong

/**
 * Pure-Kotlin state machine driving the 7-step Pairing screen (design 0130a §5 & §6).
 *
 * Talks strictly to [ControlSession] (never directly to JNI/bridge) so every branch —
 * expired invite, read-only non-admin warning, key-saved-before-request, retry/resume with the
 * same key, and cancel vs already-approved — is tested deterministically on the JVM.
 */
sealed class PairingUiState {
    object NeedsScreenLock : PairingUiState()

    data class InviteEntry(
        val inviteText: String = "",
        val checking: Boolean = false,
        val errorMessage: String? = null,
        val noticeMessage: String? = null,
    ) : PairingUiState()

    data class Preview(
        val rawInviteToken: String,
        val parsed: ParsedInvite,
        val clusterName: String = "OxideSwarm",
        val deviceName: String = "",
        val hasExistingKey: Boolean = false,
        val submitting: Boolean = false,
        val errorMessage: String? = null,
    ) : PairingUiState() {
        val isExpired: Boolean get() = parsed.expired
        val showsReadOnlyWarning: Boolean get() = !parsed.grantsAdmin
        val canContinue: Boolean get() = !parsed.expired && !submitting
    }

    data class WaitingApproval(
        val rawInviteToken: String,
        val parsed: ParsedInvite,
        val clusterName: String,
        val deviceName: String,
        val pendingId: String? = null,
        val pairingCode: String? = null,
        val masterFingerprint: String = parsed.masterFingerprint,
        val via: ConnectionVia? = null,
        val connectedAddr: String? = null,
        val cancelling: Boolean = false,
    ) : PairingUiState() {
        val keepScreenOn: Boolean get() = pairingCode != null
    }

    data class Approved(
        val clusterName: String,
        val memberId: String,
        val masterFingerprint: String,
        val ownerCommand: String,
    ) : PairingUiState()

    data class Failed(
        val rawInviteToken: String,
        val parsed: ParsedInvite,
        val clusterName: String,
        val deviceName: String,
        val errorKind: ControlErrorKind,
        val errorHeadline: String,
        val errorDetail: String? = null,
        val canRetryWithSameKey: Boolean = true,
        val cancelling: Boolean = false,
    ) : PairingUiState()
}

class PairingController(
    private val session: ControlSession,
) {
    private val attemptSeq = AtomicLong(0L)
    private val _state = MutableStateFlow<PairingUiState>(PairingUiState.InviteEntry())
    val state: StateFlow<PairingUiState> = _state.asStateFlow()

    fun setScreenLockAvailable(deviceSecure: Boolean) {
        if (!deviceSecure) {
            attemptSeq.incrementAndGet()
            _state.value = PairingUiState.NeedsScreenLock
        } else if (_state.value is PairingUiState.NeedsScreenLock) {
            _state.value = PairingUiState.InviteEntry()
        }
    }

    fun resetToInviteEntry(noticeMessage: String? = null) {
        attemptSeq.incrementAndGet()
        _state.value = PairingUiState.InviteEntry(noticeMessage = noticeMessage)
    }

    fun updateInviteDraft(text: String) {
        val cur = _state.value
        if (cur is PairingUiState.InviteEntry) {
            if (cur.inviteText == text && cur.errorMessage == null) return
            _state.value = cur.copy(inviteText = text, errorMessage = null)
        }
    }

    fun updatePreviewInputs(deviceName: String, clusterName: String) {
        val cur = _state.value
        if (cur is PairingUiState.Preview) {
            _state.value = cur.copy(
                deviceName = deviceName,
                clusterName = clusterName,
                errorMessage = null,
            )
        }
    }

    /**
     * Step 1 -> Step 2: parses the invite token without creating any key or opening a connection.
     */
    suspend fun checkInvite(
        rawToken: String,
        hasExistingKey: Boolean,
    ): Boolean {
        val trimmed = rawToken.trim()
        if (trimmed.isEmpty()) {
            _state.value = PairingUiState.InviteEntry(
                inviteText = rawToken,
                errorMessage = "Paste or type an invite token first.",
            )
            return false
        }
        _state.value = PairingUiState.InviteEntry(inviteText = trimmed, checking = true)
        return when (val res = session.previewInvite(trimmed)) {
            is ControlResult.Ok -> {
                _state.value = PairingUiState.Preview(
                    rawInviteToken = trimmed,
                    parsed = res.data,
                    // Design 0130a §5 step 3: device name starts EMPTY (never read Build.MODEL).
                    deviceName = "",
                    clusterName = "OxideSwarm",
                    hasExistingKey = hasExistingKey,
                )
                true
            }
            is ControlResult.Err -> {
                val formatted = ControlUiFormatter.formatError(
                    ControlSession.formatError(res.kind, res.message, null),
                )
                _state.value = PairingUiState.InviteEntry(
                    inviteText = trimmed,
                    errorMessage = formatted.headline,
                )
                false
            }
        }
    }

    /**
     * Step 4 -> Step 5: starts (or retries) enrollment after biometric/PIN authentication.
     *
     * When [existingKeyMaterial] is `null`, [ControlSession.startPairing] generates a keypair and
     * calls [saveEncryptedKey] **before** sending the enrollment request to the master.
     * When retrying or resuming after a crash, pass [existingKeyMaterial] so the exact same key
     * is reused (design 0130a §5 step 7 & §6).
     */
    suspend fun startOrRetryEnrollment(
        deviceName: String,
        clusterName: String,
        saveEncryptedKey: suspend (privateKey: ByteArray, pinnedMasterKeyHex: String) -> Unit,
        existingKeyMaterial: UnlockedKeyMaterial? = null,
        relayUrl: String? = null,
    ): Boolean {
        val (rawToken, parsed) = when (val cur = _state.value) {
            is PairingUiState.Preview -> cur.rawInviteToken to cur.parsed
            is PairingUiState.Failed -> cur.rawInviteToken to cur.parsed
            else -> {
                existingKeyMaterial?.wipe()
                return false
            }
        }
        if (parsed.expired) {
            existingKeyMaterial?.wipe()
            _state.value = PairingUiState.Preview(
                rawInviteToken = rawToken,
                parsed = parsed,
                clusterName = clusterName,
                deviceName = deviceName,
                errorMessage = "This invite has expired. Create a new invite on the master.",
            )
            return false
        }
        val cleanDevice = deviceName.trim()
        if (cleanDevice.isEmpty()) {
            existingKeyMaterial?.wipe()
            _state.value = PairingUiState.Preview(
                rawInviteToken = rawToken,
                parsed = parsed,
                clusterName = clusterName,
                deviceName = deviceName,
                errorMessage = "Enter a name for this phone.",
            )
            return false
        }
        val cleanCluster = clusterName.trim().ifEmpty { "OxideSwarm" }

        if (existingKeyMaterial != null &&
            !existingKeyMaterial.pinnedMasterKeyHex.equals(parsed.masterKeyHex, ignoreCase = true)
        ) {
            existingKeyMaterial.wipe()
            _state.value = PairingUiState.Preview(
                rawInviteToken = rawToken,
                parsed = parsed,
                clusterName = cleanCluster,
                deviceName = cleanDevice,
                hasExistingKey = true,
                errorMessage = "An unfinished key for a different master is stored on this phone. Remove it before pairing with a new cluster.",
            )
            return false
        }

        val myAttempt = attemptSeq.incrementAndGet()
        _state.value = PairingUiState.WaitingApproval(
            rawInviteToken = rawToken,
            parsed = parsed,
            clusterName = cleanCluster,
            deviceName = cleanDevice,
            masterFingerprint = parsed.masterFingerprint,
        )

        val res = session.startPairing(
            parsedInvite = parsed,
            rawInviteToken = rawToken,
            deviceName = cleanDevice,
            saveEncryptedKey = saveEncryptedKey,
            existingKeyMaterial = existingKeyMaterial,
            relayUrl = relayUrl,
            isCancelled = { attemptSeq.get() != myAttempt },
        )
        if (attemptSeq.get() != myAttempt) {
            return false
        }
        return applyEnrollResult(rawToken, parsed, cleanCluster, cleanDevice, res)
    }

    /**
     * Polls the active enrollment once (called periodically while in [PairingUiState.WaitingApproval]).
     */
    suspend fun pollOnce(relayUrl: String? = null): PairingUiState {
        val myAttempt = attemptSeq.get()
        val cur = _state.value as? PairingUiState.WaitingApproval ?: return _state.value
        val res = session.pollPairing(clusterName = cur.clusterName, relayUrl = relayUrl)
        if (attemptSeq.get() != myAttempt) {
            return _state.value
        }
        applyEnrollResult(cur.rawInviteToken, cur.parsed, cur.clusterName, cur.deviceName, res)
        return _state.value
    }

    /**
     * Cancels an in-progress enrollment or abandons a failed attempt.
     *
     * Increments [attemptSeq] immediately so any superseded `startPairing` / `pollPairing`
     * reply cannot overwrite the cancelled state, and serializes through [ControlSession.cancelPairing]
     * in BOTH [PairingUiState.WaitingApproval] and [PairingUiState.Failed] so any active bridge
     * enrollment session is stopped first and a concurrent approval keeps the key.
     */
    suspend fun cancelAndDeleteKey(
        deleteEncryptedKey: () -> Unit,
        relayUrl: String? = null,
    ): PairingUiState {
        when (val cur = _state.value) {
            is PairingUiState.WaitingApproval -> {
                if (cur.cancelling) return _state.value
                val myCancelAttempt = attemptSeq.incrementAndGet()
                _state.value = cur.copy(cancelling = true)
                val res = session.cancelPairing(
                    clusterName = cur.clusterName,
                    relayUrl = relayUrl,
                    deleteEncryptedKey = deleteEncryptedKey,
                )
                if (attemptSeq.get() != myCancelAttempt) {
                    return _state.value
                }
                if (res is ControlResult.Ok && res.data is EnrollState.Enrolled) {
                    val enrolled = res.data
                    _state.value = PairingUiState.Approved(
                        clusterName = cur.clusterName,
                        memberId = enrolled.memberId,
                        masterFingerprint = enrolled.masterFingerprint,
                        ownerCommand = ControlUiFormatter.ownerCommandForMember(enrolled.memberId),
                    )
                    return _state.value
                }
                _state.value = PairingUiState.InviteEntry(
                    noticeMessage = CANCELLED_KEY_DELETED_NOTICE,
                )
            }
            is PairingUiState.Failed -> {
                if (cur.cancelling) return _state.value
                val myCancelAttempt = attemptSeq.incrementAndGet()
                _state.value = cur.copy(cancelling = true)
                val res = session.cancelPairing(
                    clusterName = cur.clusterName,
                    relayUrl = relayUrl,
                    deleteEncryptedKey = deleteEncryptedKey,
                )
                if (attemptSeq.get() != myCancelAttempt) {
                    return _state.value
                }
                if (res is ControlResult.Ok && res.data is EnrollState.Enrolled) {
                    val enrolled = res.data
                    _state.value = PairingUiState.Approved(
                        clusterName = cur.clusterName,
                        memberId = enrolled.memberId,
                        masterFingerprint = enrolled.masterFingerprint,
                        ownerCommand = ControlUiFormatter.ownerCommandForMember(enrolled.memberId),
                    )
                    return _state.value
                }
                _state.value = PairingUiState.InviteEntry(
                    noticeMessage = CANCELLED_KEY_DELETED_NOTICE,
                )
            }
            is PairingUiState.Preview -> {
                attemptSeq.incrementAndGet()
                deleteEncryptedKey()
                _state.value = PairingUiState.InviteEntry(
                    noticeMessage = CANCELLED_KEY_DELETED_NOTICE,
                )
            }
            else -> {}
        }
        return _state.value
    }

    private fun applyEnrollResult(
        rawToken: String,
        parsed: ParsedInvite,
        clusterName: String,
        deviceName: String,
        res: ControlResult<EnrollState>,
    ): Boolean = when (res) {
        is ControlResult.Err -> {
            val formatted = ControlUiFormatter.formatError(
                ControlSession.formatError(res.kind, res.message, null),
            )
            _state.value = PairingUiState.Failed(
                rawInviteToken = rawToken,
                parsed = parsed,
                clusterName = clusterName,
                deviceName = deviceName,
                errorKind = res.kind,
                errorHeadline = formatted.headline,
                errorDetail = formatted.details,
                canRetryWithSameKey = true,
            )
            false
        }
        is ControlResult.Ok -> when (val enroll = res.data) {
            is EnrollState.Idle, is EnrollState.Connecting -> {
                val cur = _state.value
                if (cur !is PairingUiState.WaitingApproval) {
                    _state.value = PairingUiState.WaitingApproval(
                        rawInviteToken = rawToken,
                        parsed = parsed,
                        clusterName = clusterName,
                        deviceName = deviceName,
                        masterFingerprint = parsed.masterFingerprint,
                    )
                }
                true
            }
            is EnrollState.Pending -> {
                _state.value = PairingUiState.WaitingApproval(
                    rawInviteToken = rawToken,
                    parsed = parsed,
                    clusterName = clusterName,
                    deviceName = deviceName,
                    pendingId = enroll.pendingId,
                    pairingCode = enroll.pairingCode,
                    masterFingerprint = enroll.masterFingerprint,
                    via = enroll.via,
                    connectedAddr = enroll.connectedAddr,
                )
                true
            }
            is EnrollState.Enrolled -> {
                _state.value = PairingUiState.Approved(
                    clusterName = clusterName,
                    memberId = enroll.memberId,
                    masterFingerprint = enroll.masterFingerprint,
                    ownerCommand = ControlUiFormatter.ownerCommandForMember(enroll.memberId),
                )
                true
            }
            is EnrollState.Failed -> {
                val formatted = ControlUiFormatter.formatError(
                    ControlSession.formatError(enroll.errorKind, enroll.message, null),
                )
                _state.value = PairingUiState.Failed(
                    rawInviteToken = rawToken,
                    parsed = parsed,
                    clusterName = clusterName,
                    deviceName = deviceName,
                    errorKind = enroll.errorKind,
                    errorHeadline = formatted.headline,
                    errorDetail = formatted.details,
                    canRetryWithSameKey = true,
                )
                false
            }
            is EnrollState.Cancelled -> {
                _state.value = PairingUiState.InviteEntry(
                    noticeMessage = CANCELLED_KEY_DELETED_NOTICE,
                )
                false
            }
        }
    }

    companion object {
        const val CANCELLED_KEY_DELETED_NOTICE: String =
            "Pairing cancelled and the key on this phone was deleted. If the computer had already approved, revoke this phone's entry at the master."
    }
}
