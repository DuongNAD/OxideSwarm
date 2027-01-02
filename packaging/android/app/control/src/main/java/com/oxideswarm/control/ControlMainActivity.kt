package com.oxideswarm.control

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.ConnectivityManager
import android.net.Network
import android.os.Bundle
import android.provider.Settings
import android.text.Editable
import android.text.TextWatcher
import android.view.LayoutInflater
import android.view.Menu
import android.view.MenuItem
import android.view.View
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.CreatedInvite
import com.oxideswarm.control.api.PendingEnrollment
import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.databinding.ActivityControlMainBinding
import com.oxideswarm.control.databinding.DialogCreateInviteBinding
import com.oxideswarm.control.databinding.ItemMemberCardBinding
import com.oxideswarm.control.databinding.ItemRequestCardBinding
import com.oxideswarm.control.databinding.ItemWorkerCardBinding
import com.oxideswarm.control.keys.KeyVault
import com.oxideswarm.control.keys.VaultException
import com.oxideswarm.control.session.AndroidControlClock
import com.oxideswarm.control.session.ControlSession
import com.oxideswarm.control.session.LockReason
import com.oxideswarm.control.session.SessionState
import com.oxideswarm.control.ui.ControlAppHolder
import com.oxideswarm.control.ui.ControlBiometricHelper
import com.oxideswarm.control.ui.ControlTabsPresenter
import com.oxideswarm.control.ui.ControlTabsUiModel
import com.oxideswarm.control.ui.ControlUiFormatter
import com.oxideswarm.control.ui.MemberRowUiModel
import com.oxideswarm.control.ui.PairingController
import com.oxideswarm.control.ui.PairingUiState
import com.oxideswarm.control.ui.RequestRowUiModel
import com.oxideswarm.control.ui.WorkerRowUiModel
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import javax.crypto.Cipher

/**
 * Single launcher activity for OxideSwarm Control (design 0130a §1–§5).
 *
 * Security & lifecycle invariants:
 * - Applies `FLAG_SECURE` before drawing and on every dialog window.
 * - Deliberately reads zero data from the launch `Intent`.
 * - Talks exclusively to [ControlSession] and [KeyVault], never directly to JNI.
 * - Wipes immediately on `ACTION_SCREEN_OFF`, after 5 minutes in the background (checked both by
 *   timer and synchronously via `elapsedRealtime()` in `onStart()`), and on "Lock now".
 * - Resets connection immediately on network change (`ConnectivityManager.NetworkCallback`).
 * - Requires fresh `OwnerConfirmation` (real Keystore decryption) for `revokeMember` and
 *   approving an `admin` enrollment.
 */
class ControlMainActivity : AppCompatActivity() {
    private lateinit var binding: ActivityControlMainBinding
    private lateinit var holder: ControlAppHolder
    private val viewScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

    private val clock: AndroidControlClock get() = holder.clock
    private val keyVault: KeyVault get() = holder.keyVault
    private val session: ControlSession get() = holder.session
    private val pairingController: PairingController get() = holder.pairingController
    private val requestCodeDrafts: MutableMap<String, String> get() = holder.requestCodeDrafts

    private var selectedTabId: Int
        get() = holder.selectedTabId
        set(value) {
            holder.selectedTabId = value
        }
    private var pinnedMasterFingerprint: String?
        get() = holder.pinnedMasterFingerprint
        set(value) {
            holder.pinnedMasterFingerprint = value
        }
    private var storageCorruptMessage: String?
        get() = holder.storageCorruptMessage
        set(value) {
            holder.storageCorruptMessage = value
        }

    private var pairingPollJob: Job? = null
    private var activeNetworkId: Network? = null
    private var networkCallbackRegistered: Boolean = false
    private var screenOffRegistered: Boolean = false
    private var lastErrorDetails: String? = null
    private var lastRenderedWorkersKey: List<String> = emptyList()
    private var lastRenderedRequestsKey: List<String> = emptyList()
    private var lastRenderedMembersKey: List<String> = emptyList()
    private var updatingInviteField: Boolean = false
    private val activeDialogs: MutableList<AlertDialog> = mutableListOf()
    private var activeCreatedInviteDialog: AlertDialog? = null
    private var activeCreatedInviteToken: String? = null

    private val screenOffReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            if (intent?.action == Intent.ACTION_SCREEN_OFF) {
                holder.clearVolatileUiState()
                dismissAllDialogs()
                session.onScreenOff()
                wipeRenderedOpenViews(session.state.value)
            }
        }
    }

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            val prev = activeNetworkId
            activeNetworkId = network
            if (prev != null && prev != network) {
                session.onNetworkChanged()
            }
        }

        override fun onLost(network: Network) {
            if (activeNetworkId == network) {
                activeNetworkId = null
                session.onNetworkChanged()
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        binding = ActivityControlMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        holder = ControlAppHolder.getOrCreate(applicationContext)
        holder.ensureInitialized(ControlBiometricHelper.hasDeviceScreenLock(this))

        bindStaticControls()
        binding.bottomNav.selectedItemId = selectedTabId
        registerPlatformCallbacks()
        observeStateFlows()
    }

    override fun onStart() {
        super.onStart()
        val stillOpen = session.onForegrounded()
        if (!stillOpen && session.state.value !is SessionState.Open) {
            holder.clearVolatileUiState()
            dismissAllDialogs()
            wipeRenderedOpenViews(session.state.value)
        }
        if (session.state.value is SessionState.NoCluster && storageCorruptMessage == null) {
            pairingController.setScreenLockAvailable(ControlBiometricHelper.hasDeviceScreenLock(this))
        }
    }

    override fun onStop() {
        super.onStop()
        if (!isChangingConfigurations) {
            session.onBackgrounded()
        }
    }

    override fun onDestroy() {
        pairingPollJob?.cancel()
        unregisterPlatformCallbacks()
        dismissAllDialogs()
        if (isFinishing) {
            holder.lockNowAndClear(LockReason.MANUAL)
        }
        viewScope.cancel()
        super.onDestroy()
    }

    override fun onCreateOptionsMenu(menu: Menu): Boolean {
        menuInflater.inflate(R.menu.control_top_menu, menu)
        return true
    }

    override fun onPrepareOptionsMenu(menu: Menu): Boolean {
        val isOpen = session.state.value is SessionState.Open
        menu.findItem(R.id.menu_lock_now)?.isVisible = isOpen
        menu.findItem(R.id.menu_refresh)?.isVisible = isOpen
        return super.onPrepareOptionsMenu(menu)
    }

    override fun onOptionsItemSelected(item: MenuItem): Boolean = when (item.itemId) {
        R.id.menu_lock_now -> {
            lockSessionManually()
            true
        }
        R.id.menu_refresh -> {
            session.refreshNow()
            true
        }
        else -> super.onOptionsItemSelected(item)
    }

    // =========================================================================
    // Initialization & platform lifecycle receivers
    // =========================================================================

    private fun registerPlatformCallbacks() {
        val filter = IntentFilter(Intent.ACTION_SCREEN_OFF)
        ContextCompat.registerReceiver(
            this,
            screenOffReceiver,
            filter,
            ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        screenOffRegistered = true

        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
        if (cm != null) {
            try {
                cm.registerDefaultNetworkCallback(networkCallback)
                networkCallbackRegistered = true
            } catch (_: Exception) {
                networkCallbackRegistered = false
            }
        }
    }

    private fun unregisterPlatformCallbacks() {
        if (screenOffRegistered) {
            try {
                unregisterReceiver(screenOffReceiver)
            } catch (_: Exception) {
                // Ignore if already unregistered.
            }
            screenOffRegistered = false
        }
        if (networkCallbackRegistered) {
            val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
            try {
                cm?.unregisterNetworkCallback(networkCallback)
            } catch (_: Exception) {
                // Ignore if already unregistered.
            }
            networkCallbackRegistered = false
        }
    }

    private fun observeStateFlows() {
        viewScope.launch {
            session.state.collect { state ->
                when (state) {
                    is SessionState.Locked, is SessionState.NoCluster -> {
                        if (state is SessionState.NoCluster) {
                            holder.lockedPostSendNotice = null
                        }
                        holder.clearVolatileUiState()
                        dismissAllDialogs()
                        wipeRenderedOpenViews(state)
                    }
                    is SessionState.Open -> {
                        holder.lockedPostSendNotice = null
                    }
                    is SessionState.Opening -> Unit
                }
                invalidateOptionsMenu()
                renderTopLevel(state, pairingController.state.value)
            }
        }
        viewScope.launch {
            pairingController.state.collect { pState ->
                updatePairingPolling(pState)
                renderTopLevel(session.state.value, pState)
            }
        }
        viewScope.launch {
            holder.pendingCreatedInvite.collect { invite ->
                if (invite == null || session.state.value !is SessionState.Open) {
                    dismissCreatedInviteDialogOnly()
                } else if (
                    activeCreatedInviteToken != invite.inviteToken ||
                    activeCreatedInviteDialog?.isShowing != true
                ) {
                    showCreatedInviteDialog(invite)
                }
            }
        }
        viewScope.launch {
            holder.pendingErrorNotice.collect { notice ->
                if (notice != null) {
                    holder.pendingErrorNotice.value = null
                    displayControlError(notice)
                }
            }
        }
    }

    // =========================================================================
    // Static button listeners
    // =========================================================================

    private fun bindStaticControls() {
        binding.buttonUnlock.setOnClickListener { startBiometricUnlock() }
        binding.buttonResetCorrupt.setOnClickListener { confirmRemoveCluster() }

        binding.bottomNav.setOnItemSelectedListener { item ->
            selectedTabId = item.itemId
            updateSelectedTabVisibility()
            true
        }

        binding.buttonTryNow.setOnClickListener { session.refreshNow() }
        binding.buttonErrorDetails.setOnClickListener {
            val details = lastErrorDetails ?: return@setOnClickListener
            showErrorDetailsDialog(details)
        }

        binding.buttonInviteMachine.setOnClickListener { showCreateInviteDialog() }
        binding.buttonPhoneLockNow.setOnClickListener { lockSessionManually() }
        binding.buttonRemoveCluster.setOnClickListener { confirmRemoveCluster() }
        binding.buttonCopyPhoneOwnerCmd.setOnClickListener {
            val cmd = binding.textPhoneOwnerCommand.text.toString()
            if (cmd.isNotEmpty()) {
                ControlBiometricHelper.copyToClipboard(this, "owner_command", cmd, sensitive = false)
                showToast(getString(R.string.command_copied_toast))
            }
        }

        bindPairingControls()
    }

    private fun bindPairingControls() {
        val p = binding.includePairing
        p.buttonOpenSecuritySettings.setOnClickListener {
            startActivity(Intent(Settings.ACTION_SECURITY_SETTINGS))
        }
        p.editInviteToken.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) = Unit
            override fun afterTextChanged(s: Editable?) {
                if (updatingInviteField) return
                pairingController.updateInviteDraft(s?.toString().orEmpty())
            }
        })
        p.buttonPasteInvite.setOnClickListener {
            val pasted = ControlBiometricHelper.readClipboardOnceAndClear(this)
            if (pasted == null) {
                showToast(getString(R.string.pairing_clipboard_empty))
            } else {
                updatingInviteField = true
                p.editInviteToken.setText(pasted)
                p.editInviteToken.setSelection(pasted.length)
                updatingInviteField = false
                pairingController.updateInviteDraft(pasted)
                showToast(getString(R.string.pairing_clipboard_pasted_cleared))
            }
        }
        p.buttonCheckInvite.setOnClickListener {
            val raw = p.editInviteToken.text.toString()
            holder.scope.launch {
                pairingController.checkInvite(raw, hasExistingKey = keyVault.hasKeyFile())
            }
        }
        p.buttonBackToInvite.setOnClickListener {
            pairingController.resetToInviteEntry()
        }
        p.buttonConfirmBiometricPair.setOnClickListener {
            val deviceName = p.editDeviceName.text.toString()
            val clusterName = p.editClusterName.text.toString()
            pairingController.updatePreviewInputs(deviceName, clusterName)
            initiatePairingBiometric(deviceName = deviceName, clusterName = clusterName, isRetry = false)
        }
        p.buttonCancelPairing.setOnClickListener {
            holder.scope.launch {
                pairingController.cancelAndDeleteKey(deleteEncryptedKey = { keyVault.deleteAll() })
            }
        }
        p.buttonCopyApprovedOwnerCmd.setOnClickListener {
            val cmd = p.textApprovedOwnerCommand.text.toString()
            if (cmd.isNotEmpty()) {
                ControlBiometricHelper.copyToClipboard(this, "owner_command", cmd, sensitive = false)
                showToast(getString(R.string.command_copied_toast))
            }
        }
        p.buttonOpenClusterAfterPairing.setOnClickListener {
            pairingController.resetToInviteEntry()
            startBiometricUnlock()
        }
        p.buttonRetrySameKey.setOnClickListener {
            val failed = pairingController.state.value as? PairingUiState.Failed ?: return@setOnClickListener
            initiatePairingBiometric(
                deviceName = failed.deviceName,
                clusterName = failed.clusterName,
                isRetry = true,
            )
        }
        p.buttonCancelDeleteKey.setOnClickListener {
            holder.scope.launch {
                pairingController.cancelAndDeleteKey(deleteEncryptedKey = { keyVault.deleteAll() })
            }
        }
    }

    // =========================================================================
    // Rendering
    // =========================================================================

    private fun renderTopLevel(sessionState: SessionState, pairingState: PairingUiState) {
        val showApprovedOverlay = pairingState is PairingUiState.Approved
        if (storageCorruptMessage != null) {
            setKeepScreenOn(false)
            clearInviteFieldIfNonEmpty()
            wipeRenderedOpenViews(sessionState)
            binding.layoutCorrupt.visibility = View.VISIBLE
            binding.layoutLocked.visibility = View.GONE
            binding.includePairing.root.visibility = View.GONE
            binding.layoutOpen.visibility = View.GONE
            return
        }

        binding.layoutCorrupt.visibility = View.GONE

        if (showApprovedOverlay || sessionState is SessionState.NoCluster) {
            binding.layoutLocked.visibility = View.GONE
            binding.layoutOpen.visibility = View.GONE
            binding.includePairing.root.visibility = View.VISIBLE
            renderPairing(pairingState)
            return
        }

        setKeepScreenOn(false)
        clearInviteFieldIfNonEmpty()
        binding.includePairing.root.visibility = View.GONE

        when (sessionState) {
            is SessionState.Locked -> {
                binding.layoutOpen.visibility = View.GONE
                binding.layoutLocked.visibility = View.VISIBLE
                binding.textLockedClusterName.text =
                    ControlUiFormatter.sanitizeDisplayText(sessionState.profile.name)
                        .ifEmpty { getString(R.string.locked_title) }
                val baseReason = lockReasonText(sessionState.reason)
                val postSendNotice = holder.lockedPostSendNotice
                binding.textLockedReason.text = if (!postSendNotice.isNullOrBlank()) {
                    getString(R.string.locked_reason_with_notice, baseReason, postSendNotice)
                } else {
                    baseReason
                }
                binding.progressOpening.visibility = View.GONE
                binding.textOpeningStatus.visibility = View.GONE
                binding.buttonUnlock.visibility = View.VISIBLE
                binding.buttonUnlock.isEnabled = true
            }
            is SessionState.Opening -> {
                binding.layoutOpen.visibility = View.GONE
                binding.layoutLocked.visibility = View.VISIBLE
                binding.textLockedClusterName.text =
                    ControlUiFormatter.sanitizeDisplayText(sessionState.profile.name)
                        .ifEmpty { getString(R.string.locked_title) }
                binding.textLockedReason.text = getString(R.string.opening_status)
                binding.progressOpening.visibility = View.VISIBLE
                binding.textOpeningStatus.visibility = View.VISIBLE
                binding.buttonUnlock.visibility = View.GONE
            }
            is SessionState.Open -> {
                binding.layoutLocked.visibility = View.GONE
                binding.layoutOpen.visibility = View.VISIBLE
                val model = ControlTabsPresenter.build(
                    state = sessionState,
                    pinnedMasterFingerprint = pinnedMasterFingerprint,
                    nowWallMs = clock.wallClockMs(),
                )
                renderTabs(model)
            }
            is SessionState.NoCluster -> Unit
        }
    }

    private fun lockReasonText(reason: LockReason): String = when (reason) {
        LockReason.INITIAL -> getString(R.string.locked_reason_initial)
        LockReason.MANUAL -> getString(R.string.locked_reason_manual)
        LockReason.SCREEN_OFF -> getString(R.string.locked_reason_screen_off)
        LockReason.BACKGROUND_TIMEOUT -> getString(R.string.locked_reason_background)
        LockReason.KEY_INVALIDATED -> getString(R.string.locked_reason_key_invalidated)
    }

    private fun renderPairing(state: PairingUiState) {
        val p = binding.includePairing
        p.sectionNoScreenLock.visibility =
            if (state is PairingUiState.NeedsScreenLock) View.VISIBLE else View.GONE
        p.sectionInviteEntry.visibility =
            if (state is PairingUiState.InviteEntry) View.VISIBLE else View.GONE
        p.sectionPreview.visibility =
            if (state is PairingUiState.Preview) View.VISIBLE else View.GONE
        p.sectionWaiting.visibility =
            if (state is PairingUiState.WaitingApproval) View.VISIBLE else View.GONE
        p.sectionApproved.visibility =
            if (state is PairingUiState.Approved) View.VISIBLE else View.GONE
        p.sectionFailed.visibility =
            if (state is PairingUiState.Failed) View.VISIBLE else View.GONE

        setKeepScreenOn(state is PairingUiState.WaitingApproval && state.keepScreenOn)

        if (state !is PairingUiState.InviteEntry) {
            clearInviteFieldIfNonEmpty()
        }

        when (state) {
            is PairingUiState.NeedsScreenLock -> Unit
            is PairingUiState.InviteEntry -> {
                val currentFieldText = p.editInviteToken.text?.toString().orEmpty()
                if (currentFieldText != state.inviteText) {
                    updatingInviteField = true
                    p.editInviteToken.setText(state.inviteText)
                    p.editInviteToken.setSelection(p.editInviteToken.text?.length ?: 0)
                    updatingInviteField = false
                }
                p.textPairingNotice.visibility =
                    if (!state.noticeMessage.isNullOrBlank()) View.VISIBLE else View.GONE
                p.textPairingNotice.text = state.noticeMessage.orEmpty()
                p.textInviteError.visibility =
                    if (!state.errorMessage.isNullOrBlank()) View.VISIBLE else View.GONE
                p.textInviteError.text = state.errorMessage.orEmpty()
                p.buttonCheckInvite.isEnabled = !state.checking
                p.buttonCheckInvite.text = if (state.checking) {
                    getString(R.string.pairing_checking_invite)
                } else {
                    getString(R.string.pairing_check_invite)
                }
            }
            is PairingUiState.Preview -> {
                val rolesText = state.parsed.roles.joinToString(", ").ifEmpty { "none" }
                val validUntil = ControlUiFormatter.formatDateTimeSeconds(state.parsed.expiresAt)
                p.textPreviewMasterKey.text =
                    getString(R.string.pairing_preview_master_key, state.parsed.masterFingerprint)
                p.textPreviewRoles.text = getString(R.string.pairing_preview_roles, rolesText)
                p.textPreviewValidUntil.text =
                    getString(R.string.pairing_preview_valid_until, validUntil)
                p.textPreviewExpired.visibility =
                    if (state.isExpired) View.VISIBLE else View.GONE
                p.textPreviewReadOnlyWarning.visibility =
                    if (!state.isExpired && state.showsReadOnlyWarning) View.VISIBLE else View.GONE
                p.sectionPreviewInputs.visibility =
                    if (state.isExpired) View.GONE else View.VISIBLE
                p.textPreviewError.visibility =
                    if (!state.errorMessage.isNullOrBlank()) View.VISIBLE else View.GONE
                p.textPreviewError.text = state.errorMessage.orEmpty()
                p.buttonConfirmBiometricPair.isEnabled = state.canContinue
            }
            is PairingUiState.WaitingApproval -> {
                val hasCode = !state.pairingCode.isNullOrBlank()
                p.progressWaiting.visibility = if (hasCode) View.GONE else View.VISIBLE
                p.textWaitingConnecting.visibility = if (hasCode) View.GONE else View.VISIBLE
                p.textPairingBigCode.visibility = if (hasCode) View.VISIBLE else View.GONE
                p.textCompareCodeBody.visibility = if (hasCode) View.VISIBLE else View.GONE
                if (hasCode) {
                    p.textPairingBigCode.text =
                        ControlUiFormatter.formatSixDigitCodeForDisplay(state.pairingCode.orEmpty())
                }
                p.textWaitingMasterKey.text =
                    getString(R.string.pairing_master_key_short, state.masterFingerprint)
                p.buttonCancelPairing.isEnabled = !state.cancelling
            }
            is PairingUiState.Approved -> {
                p.textApprovedOwnerCommand.text = state.ownerCommand
            }
            is PairingUiState.Failed -> {
                p.textFailedHeadline.text = state.errorHeadline
                p.textFailedDetail.visibility =
                    if (!state.errorDetail.isNullOrBlank()) View.VISIBLE else View.GONE
                p.textFailedDetail.text = state.errorDetail.orEmpty()
                p.buttonRetrySameKey.visibility =
                    if (state.canRetryWithSameKey) View.VISIBLE else View.GONE
                p.buttonRetrySameKey.isEnabled = !state.cancelling
                p.buttonCancelDeleteKey.isEnabled = !state.cancelling
            }
        }
    }

    private fun renderTabs(model: ControlTabsUiModel) {
        updateSelectedTabVisibility()
        if (model.pendingBadgeCount > 0) {
            val badge = binding.bottomNav.getOrCreateBadge(R.id.tab_requests)
            badge.isVisible = true
            badge.number = model.pendingBadgeCount
        } else {
            binding.bottomNav.removeBadge(R.id.tab_requests)
        }

        // Tab 1: Cluster
        val c = model.cluster
        binding.textConnectionHeadline.text = c.connectionHeadline
        binding.textConnectionSubtitle.visibility =
            if (!c.connectionSubtitle.isNullOrBlank()) View.VISIBLE else View.GONE
        binding.textConnectionSubtitle.text = c.connectionSubtitle.orEmpty()
        binding.textDataAge.visibility =
            if (!c.dataAgeText.isNullOrBlank()) View.VISIBLE else View.GONE
        binding.textDataAge.text = c.dataAgeText.orEmpty()

        lastErrorDetails = c.error?.details
        binding.layoutErrorActions.visibility = if (c.showTryNow) View.VISIBLE else View.GONE
        binding.buttonErrorDetails.visibility =
            if (!c.error?.details.isNullOrBlank()) View.VISIBLE else View.GONE

        if (c.goneWorkerNames.isNotEmpty()) {
            binding.textGoneWorkersBanner.visibility = View.VISIBLE
            binding.textGoneWorkersBanner.text = getString(
                R.string.cluster_gone_banner,
                c.goneWorkerNames.joinToString(", "),
            )
        } else {
            binding.textGoneWorkersBanner.visibility = View.GONE
        }

        binding.textCountRunning.text = c.runningTasks.toString()
        binding.textCountWaiting.text = c.waitingTasks.toString()
        binding.textCountFailed.text = c.failedTasks.toString()

        binding.textNoWorkers.visibility =
            if (c.hasData && c.workers.isEmpty()) View.VISIBLE else View.GONE
        renderWorkersList(c.workers)

        // Tab 2: Requests
        binding.textRequestsEmpty.visibility =
            if (model.requests.isEmpty()) View.VISIBLE else View.GONE
        renderRequestsList(model.requests)

        // Tab 3: Members
        binding.textMembersEmpty.visibility =
            if (model.members.isEmpty()) View.VISIBLE else View.GONE
        renderMembersList(model.members)

        // Tab 4: This phone
        val tp = model.thisPhone
        if (tp != null) {
            binding.textPhoneClusterName.text = tp.clusterName
            binding.textPhoneKeyFingerprint.text = tp.phoneKeyFingerprint
            binding.textMasterKeyFingerprint.text = tp.masterKeyFingerprint
            binding.textPairedOn.text = tp.pairedOnText
            binding.textPhoneOwnerCommand.text = tp.ownerCommand
        } else {
            binding.textPhoneClusterName.text = ""
            binding.textPhoneKeyFingerprint.text = ""
            binding.textMasterKeyFingerprint.text = ""
            binding.textPairedOn.text = ""
            binding.textPhoneOwnerCommand.text = ""
        }
    }

    private fun wipeRenderedOpenViews(state: SessionState) {
        lastErrorDetails = null
        lastRenderedWorkersKey = emptyList()
        lastRenderedRequestsKey = emptyList()
        lastRenderedMembersKey = emptyList()
        renderTabs(
            ControlTabsPresenter.build(
                state = state,
                pinnedMasterFingerprint = null,
                nowWallMs = clock.wallClockMs(),
            ),
        )
    }

    private fun clearInviteFieldIfNonEmpty() {
        val field = binding.includePairing.editInviteToken
        if (!field.text.isNullOrEmpty()) {
            updatingInviteField = true
            field.setText("")
            updatingInviteField = false
        }
    }

    private fun updateSelectedTabVisibility() {
        binding.scrollTabCluster.visibility =
            if (selectedTabId == R.id.tab_cluster) View.VISIBLE else View.GONE
        binding.scrollTabRequests.visibility =
            if (selectedTabId == R.id.tab_requests) View.VISIBLE else View.GONE
        binding.scrollTabMembers.visibility =
            if (selectedTabId == R.id.tab_members) View.VISIBLE else View.GONE
        binding.scrollTabThisPhone.visibility =
            if (selectedTabId == R.id.tab_this_phone) View.VISIBLE else View.GONE
    }

    private fun renderWorkersList(workers: List<WorkerRowUiModel>) {
        val renderKey = workers.map {
            "${it.displayName}|${it.systemText}|${it.coresAndRamText}|${it.gpuText}"
        }
        if (renderKey == lastRenderedWorkersKey && binding.containerWorkers.childCount == workers.size) {
            for (i in workers.indices) {
                val child = binding.containerWorkers.getChildAt(i)
                val loadView = child.findViewById<android.widget.TextView>(R.id.textWorkerLoad)
                if (loadView != null && loadView.text.toString() != workers[i].loadText) {
                    loadView.text = workers[i].loadText
                }
            }
            return
        }
        lastRenderedWorkersKey = renderKey
        binding.containerWorkers.removeAllViews()
        val inflater = LayoutInflater.from(this)
        for (w in workers) {
            val item = ItemWorkerCardBinding.inflate(inflater, binding.containerWorkers, false)
            item.textWorkerName.text = w.displayName
            item.textWorkerSystem.text = w.systemText
            item.textWorkerHardware.text =
                getString(R.string.worker_hardware_format, w.coresAndRamText, w.gpuText)
            item.textWorkerLoad.text = w.loadText
            binding.containerWorkers.addView(item.root)
        }
    }

    private fun renderRequestsList(requests: List<RequestRowUiModel>) {
        val activeIds = requests.map { it.raw.pendingId }.toSet()
        requestCodeDrafts.keys.retainAll(activeIds)
        val renderKey = requests.map {
            "${it.raw.pendingId}|${it.displayName}|${it.systemText}|${it.rolesText}|${it.requiresOwnerConfirmation}"
        }
        if (renderKey == lastRenderedRequestsKey && binding.containerRequests.childCount == requests.size) {
            for (i in requests.indices) {
                val child = binding.containerRequests.getChildAt(i)
                val metaView = child.findViewById<android.widget.TextView>(R.id.textRequestMeta)
                val req = requests[i]
                val newMeta = getString(
                    R.string.request_meta_format,
                    req.systemText,
                    req.rolesText,
                    req.ageText,
                )
                if (metaView != null && metaView.text.toString() != newMeta) {
                    metaView.text = newMeta
                }
            }
            return
        }
        lastRenderedRequestsKey = renderKey
        binding.containerRequests.removeAllViews()
        val inflater = LayoutInflater.from(this)
        for (req in requests) {
            val item = ItemRequestCardBinding.inflate(inflater, binding.containerRequests, false)
            item.textRequestName.text = req.displayName
            item.textRequestMeta.text = getString(
                R.string.request_meta_format,
                req.systemText,
                req.rolesText,
                req.ageText,
            )
            item.textRequestAdminWarning.visibility =
                if (req.requiresOwnerConfirmation) View.VISIBLE else View.GONE

            // Design 0130a §5: code field is NEVER pre-filled; preserve only what the user typed.
            val existingDraft = requestCodeDrafts[req.raw.pendingId].orEmpty()
            item.editRequestCode.setText(existingDraft)
            item.editRequestCode.addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) = Unit
                override fun afterTextChanged(s: Editable?) {
                    requestCodeDrafts[req.raw.pendingId] = s?.toString().orEmpty()
                    item.textRequestCodeError.visibility = View.GONE
                }
            })

            item.buttonApproveRequest.setOnClickListener {
                val entered = item.editRequestCode.text.toString()
                val parsedCode = ControlUiFormatter.parseSixDigitCode(entered)
                if (parsedCode == null) {
                    item.textRequestCodeError.visibility = View.VISIBLE
                    return@setOnClickListener
                }
                item.textRequestCodeError.visibility = View.GONE
                onApproveRequestClicked(req, parsedCode)
            }
            item.buttonRejectRequest.setOnClickListener {
                confirmRejectRequest(req)
            }
            binding.containerRequests.addView(item.root)
        }
    }

    private fun renderMembersList(members: List<MemberRowUiModel>) {
        val renderKey = members.map {
            "${it.raw.id}|${it.displayName}|${it.editableName}|${it.rolesText}|${it.isThisPhone}|${it.canRevoke}"
        }
        if (renderKey == lastRenderedMembersKey && binding.containerMembers.childCount == members.size) {
            for (i in members.indices) {
                val child = binding.containerMembers.getChildAt(i)
                val metaView = child.findViewById<android.widget.TextView>(R.id.textMemberMeta)
                val m = members[i]
                val newMeta = getString(
                    R.string.member_meta_format,
                    m.rolesText,
                    m.lastSeenText,
                )
                if (metaView != null && metaView.text.toString() != newMeta) {
                    metaView.text = newMeta
                }
            }
            return
        }
        lastRenderedMembersKey = renderKey
        binding.containerMembers.removeAllViews()
        val inflater = LayoutInflater.from(this)
        for (m in members) {
            val item = ItemMemberCardBinding.inflate(inflater, binding.containerMembers, false)
            item.textMemberName.text = if (m.isThisPhone) {
                getString(R.string.member_this_phone_suffix, m.displayName)
            } else {
                m.displayName
            }
            item.textMemberMeta.text = getString(
                R.string.member_meta_format,
                m.rolesText,
                m.lastSeenText,
            )
            item.buttonRenameMember.setOnClickListener { showRenameMemberDialog(m) }
            // Design 0130a §5: this phone's own entry has NO "Revoke" button.
            item.buttonRevokeMember.visibility = if (m.canRevoke) View.VISIBLE else View.GONE
            if (m.canRevoke) {
                item.buttonRevokeMember.setOnClickListener { confirmRevokeMember(m) }
            }
            binding.containerMembers.addView(item.root)
        }
    }

    // =========================================================================
    // Biometric / KeyVault flows (unlock, pairing, OwnerConfirmation)
    // =========================================================================

    private fun startBiometricUnlock() {
        val cipher = try {
            keyVault.prepareDecryptCipher()
        } catch (e: VaultException.KeyInvalidated) {
            handleKeyPermanentlyInvalidated()
            return
        } catch (e: VaultException.Corrupt) {
            storageCorruptMessage = e.message
            renderTopLevel(session.state.value, pairingController.state.value)
            return
        } catch (e: VaultException.NotFound) {
            // Cluster file exists without owner_key.bin; surface clearly without silent overwrite.
            storageCorruptMessage = e.message
            renderTopLevel(session.state.value, pairingController.state.value)
            return
        } catch (e: VaultException) {
            showToast(e.message ?: getString(R.string.biometric_auth_failed_retry))
            return
        }

        ControlBiometricHelper.authenticateWithCipher(
            activity = this,
            title = getString(R.string.biometric_unlock_title),
            subtitle = getString(R.string.biometric_unlock_subtitle),
            cipher = cipher,
            onSucceeded = { authedCipher -> completeUnlockWithCipher(authedCipher) },
            onFailedOrCancelled = { msg ->
                if (!msg.isNullOrBlank()) {
                    showToast(msg)
                }
            },
        )
    }

    private fun completeUnlockWithCipher(authedCipher: Cipher) {
        val unlocked: UnlockedKeyMaterial = try {
            keyVault.loadWithCipher(authedCipher)
        } catch (e: VaultException.KeyInvalidated) {
            handleKeyPermanentlyInvalidated()
            return
        } catch (e: VaultException.AuthRequired) {
            showToast(getString(R.string.biometric_auth_failed_retry))
            return
        } catch (e: VaultException.Corrupt) {
            storageCorruptMessage = e.message
            renderTopLevel(session.state.value, pairingController.state.value)
            return
        } catch (e: VaultException) {
            showToast(e.message ?: getString(R.string.biometric_auth_failed_retry))
            return
        }

        val masterFp = ControlUiFormatter.fingerprintFromPublicKeyHex(unlocked.pinnedMasterKeyHex)
        holder.scope.launch {
            val res = session.unlock(unlocked)
            if (res is ControlResult.Ok) {
                pinnedMasterFingerprint = masterFp
                if (!isFinishing && !isDestroyed) {
                    renderTopLevel(session.state.value, pairingController.state.value)
                }
            } else if (res is ControlResult.Err && !isFinishing && !isDestroyed) {
                val err = ControlUiFormatter.formatError(
                    ControlSession.formatError(res.kind, res.message, null),
                )
                showToast(err.headline)
            }
        }
    }

    private fun initiatePairingBiometric(
        deviceName: String,
        clusterName: String,
        isRetry: Boolean,
    ) {
        val cleanDevice = deviceName.trim()
        if (cleanDevice.isEmpty()) {
            pairingController.updatePreviewInputs(deviceName, clusterName)
            holder.scope.launch {
                pairingController.startOrRetryEnrollment(
                    deviceName = deviceName,
                    clusterName = clusterName,
                    saveEncryptedKey = { _, _ -> },
                )
            }
            return
        }

        val shouldReuseExisting = isRetry || keyVault.hasKeyFile()
        if (shouldReuseExisting) {
            val decryptCipher = try {
                keyVault.prepareDecryptCipher()
            } catch (e: VaultException.KeyInvalidated) {
                handleKeyPermanentlyInvalidated()
                return
            } catch (e: VaultException.Corrupt) {
                storageCorruptMessage = e.message
                renderTopLevel(session.state.value, pairingController.state.value)
                return
            } catch (e: VaultException.NotFound) {
                // Fall through to fresh encrypt if key disappeared.
                startFreshPairingEncrypt(cleanDevice, clusterName)
                return
            } catch (e: VaultException) {
                showToast(e.message ?: getString(R.string.biometric_auth_failed_retry))
                return
            }

            ControlBiometricHelper.authenticateWithCipher(
                activity = this,
                title = getString(R.string.biometric_pair_reuse_title),
                subtitle = getString(R.string.biometric_pair_reuse_subtitle),
                cipher = decryptCipher,
                onSucceeded = { authedCipher ->
                    val existing = try {
                        keyVault.loadWithCipher(authedCipher)
                    } catch (e: VaultException.KeyInvalidated) {
                        handleKeyPermanentlyInvalidated()
                        return@authenticateWithCipher
                    } catch (e: VaultException.AuthRequired) {
                        showToast(getString(R.string.biometric_auth_failed_retry))
                        return@authenticateWithCipher
                    } catch (e: VaultException.Corrupt) {
                        storageCorruptMessage = e.message
                        renderTopLevel(session.state.value, pairingController.state.value)
                        return@authenticateWithCipher
                    } catch (e: VaultException) {
                        showToast(e.message ?: getString(R.string.biometric_auth_failed_retry))
                        return@authenticateWithCipher
                    }

                    val expectedMaster = when (val st = pairingController.state.value) {
                        is PairingUiState.Preview -> st.parsed.masterKeyHex
                        is PairingUiState.Failed -> st.parsed.masterKeyHex
                        else -> null
                    }
                    if (expectedMaster != null &&
                        !existing.pinnedMasterKeyHex.equals(expectedMaster, ignoreCase = true)
                    ) {
                        existing.wipe()
                        promptClearMismatchedPairingKey(cleanDevice, clusterName)
                        return@authenticateWithCipher
                    }

                    holder.scope.launch {
                        pairingController.startOrRetryEnrollment(
                            deviceName = cleanDevice,
                            clusterName = clusterName,
                            saveEncryptedKey = { _, _ -> },
                            existingKeyMaterial = existing,
                        )
                    }
                },
                onFailedOrCancelled = { msg ->
                    if (!msg.isNullOrBlank()) showToast(msg)
                },
            )
            return
        }

        startFreshPairingEncrypt(cleanDevice, clusterName)
    }

    private fun startFreshPairingEncrypt(deviceName: String, clusterName: String) {
        val encryptCipher = try {
            keyVault.prepareEncryptCipher(allowOverwriteExisting = false)
        } catch (e: VaultException.KeyInvalidated) {
            handleKeyPermanentlyInvalidated()
            return
        } catch (e: VaultException.Corrupt) {
            storageCorruptMessage = e.message
            renderTopLevel(session.state.value, pairingController.state.value)
            return
        } catch (e: VaultException.AlreadyExists) {
            initiatePairingBiometric(deviceName, clusterName, isRetry = true)
            return
        } catch (e: VaultException) {
            showToast(e.message ?: getString(R.string.biometric_auth_failed_retry))
            return
        }

        ControlBiometricHelper.authenticateWithCipher(
            activity = this,
            title = getString(R.string.biometric_pair_save_title),
            subtitle = getString(R.string.biometric_pair_save_subtitle),
            cipher = encryptCipher,
            onSucceeded = { authedCipher ->
                holder.scope.launch {
                    pairingController.startOrRetryEnrollment(
                        deviceName = deviceName,
                        clusterName = clusterName,
                        saveEncryptedKey = { privateKey, pinnedMasterKeyHex ->
                            keyVault.saveWithCipher(
                                cipher = authedCipher,
                                privateKey = privateKey,
                                pinnedMasterKeyHex = pinnedMasterKeyHex,
                                allowOverwriteExisting = false,
                            )
                        },
                        existingKeyMaterial = null,
                    )
                }
            },
            onFailedOrCancelled = { msg ->
                if (!msg.isNullOrBlank()) showToast(msg)
            },
        )
    }

    private fun promptClearMismatchedPairingKey(deviceName: String, clusterName: String) {
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.pairing_existing_key_mismatch_title)
            .setMessage(R.string.pairing_existing_key_mismatch_body)
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.pairing_delete_and_continue) { _, _ ->
                keyVault.deleteAll()
                startFreshPairingEncrypt(deviceName, clusterName)
            }
            .create()
        showTrackedSecureDialog(dialog)
    }

    private fun requestOwnerConfirmation(
        title: String,
        subtitle: String,
        onConfirmed: (com.oxideswarm.control.keys.OwnerConfirmation) -> Unit,
    ) {
        val cipher = try {
            keyVault.prepareDecryptCipher()
        } catch (e: VaultException.KeyInvalidated) {
            handleKeyPermanentlyInvalidated()
            return
        } catch (e: VaultException) {
            showToast(e.message ?: getString(R.string.biometric_auth_failed_retry))
            return
        }

        ControlBiometricHelper.authenticateWithCipher(
            activity = this,
            title = title,
            subtitle = subtitle,
            cipher = cipher,
            onSucceeded = { authedCipher ->
                val confirmation = try {
                    keyVault.confirmOwner(authedCipher, clock)
                } catch (e: VaultException.KeyInvalidated) {
                    handleKeyPermanentlyInvalidated()
                    return@authenticateWithCipher
                } catch (e: VaultException.AuthRequired) {
                    showToast(getString(R.string.biometric_auth_failed_retry))
                    return@authenticateWithCipher
                } catch (e: VaultException) {
                    showToast(e.message ?: getString(R.string.biometric_auth_failed_retry))
                    return@authenticateWithCipher
                }
                onConfirmed(confirmation)
            },
            onFailedOrCancelled = { msg ->
                if (!msg.isNullOrBlank()) showToast(msg)
            },
        )
    }

    private fun handleKeyPermanentlyInvalidated() {
        dismissAllDialogs()
        holder.clearVolatileUiState()
        holder.lockedPostSendNotice = null
        storageCorruptMessage = null
        session.removeCluster { keyVault.deleteAll() }
        pairingController.resetToInviteEntry(
            noticeMessage = getString(R.string.locked_reason_key_invalidated),
        )
        pairingController.setScreenLockAvailable(ControlBiometricHelper.hasDeviceScreenLock(this))
    }

    // =========================================================================
    // Tab actions (Requests, Members, Invites, This phone)
    // =========================================================================

    private fun onApproveRequestClicked(req: RequestRowUiModel, parsedCode: String) {
        if (req.requiresOwnerConfirmation) {
            val dialog = MaterialAlertDialogBuilder(this)
                .setTitle(R.string.confirm_admin_approve_title)
                .setMessage(getString(R.string.confirm_admin_approve_body, req.displayName))
                .setNegativeButton(R.string.action_cancel, null)
                .setPositiveButton(R.string.action_approve) { _, _ ->
                    requestOwnerConfirmation(
                        title = getString(R.string.biometric_confirm_admin_title),
                        subtitle = getString(R.string.biometric_confirm_admin_subtitle),
                    ) { confirmation ->
                        executeApprove(req.raw, parsedCode, confirmation)
                    }
                }
                .create()
            showTrackedSecureDialog(dialog)
        } else {
            executeApprove(req.raw, parsedCode, confirmation = null)
        }
    }

    private fun executeApprove(
        pending: PendingEnrollment,
        parsedCode: String,
        confirmation: com.oxideswarm.control.keys.OwnerConfirmation?,
    ) {
        viewScope.launch {
            val res = if (confirmation != null) {
                session.approveAdminEnrollment(pending, parsedCode, confirmation)
            } else {
                session.approveEnrollment(pending, parsedCode)
            }
            when (res) {
                is ControlResult.Ok -> {
                    requestCodeDrafts.remove(pending.pendingId)
                    showToast(
                        getString(
                            R.string.request_approved_toast,
                            ControlUiFormatter.sanitizeDisplayText(res.data.name),
                        ),
                    )
                }
                is ControlResult.Err -> showControlError(res.kind, res.message)
            }
        }
    }

    private fun confirmRejectRequest(req: RequestRowUiModel) {
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.confirm_reject_title)
            .setMessage(getString(R.string.confirm_reject_body, req.displayName))
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.action_reject) { _, _ ->
                viewScope.launch {
                    when (val res = session.rejectEnrollment(req.raw.pendingId)) {
                        is ControlResult.Ok -> {
                            requestCodeDrafts.remove(req.raw.pendingId)
                            showToast(getString(R.string.request_rejected_toast))
                        }
                        is ControlResult.Err -> showControlError(res.kind, res.message)
                    }
                }
            }
            .create()
        showTrackedSecureDialog(dialog)
    }

    private fun showRenameMemberDialog(member: MemberRowUiModel) {
        val input = EditText(this).apply {
            setText(member.editableName)
            hint = getString(R.string.rename_dialog_hint)
            importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            imeOptions = EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            isSaveEnabled = false
            setSingleLine(true)
        }
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.rename_dialog_title)
            .setView(input)
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.action_save) { _, _ ->
                val clean = ControlUiFormatter.sanitizeDisplayText(input.text.toString())
                if (clean.isNotEmpty()) {
                    viewScope.launch {
                        when (val res = session.renameMember(member.raw.id, clean)) {
                            is ControlResult.Ok -> showToast(getString(R.string.member_renamed_toast))
                            is ControlResult.Err -> showControlError(res.kind, res.message)
                        }
                    }
                }
            }
            .create()
        showTrackedSecureDialog(dialog)
    }

    private fun confirmRevokeMember(member: MemberRowUiModel) {
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.confirm_revoke_title)
            .setMessage(getString(R.string.confirm_revoke_body, member.displayName))
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.action_revoke) { _, _ ->
                requestOwnerConfirmation(
                    title = getString(R.string.biometric_confirm_revoke_title),
                    subtitle = getString(R.string.biometric_confirm_revoke_subtitle, member.displayName),
                ) { confirmation ->
                    viewScope.launch {
                        when (val res = session.revokeMember(member.raw.id, confirmation)) {
                            is ControlResult.Ok -> showToast(getString(R.string.member_revoked_toast))
                            is ControlResult.Err -> showControlError(res.kind, res.message)
                        }
                    }
                }
            }
            .create()
        showTrackedSecureDialog(dialog)
    }

    private fun showCreateInviteDialog() {
        val dialogBinding = DialogCreateInviteBinding.inflate(LayoutInflater.from(this))
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.invite_dialog_title)
            .setView(dialogBinding.root)
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.action_create_invite) { _, _ ->
                // Design 0130a §5: worker or client only (no admin), 15m/1h/1d, 1 use, approval always on.
                val role = if (dialogBinding.radioRoleClient.isChecked) {
                    ControlUiFormatter.InviteRoleOption.CLIENT.wireRole
                } else {
                    ControlUiFormatter.InviteRoleOption.WORKER.wireRole
                }
                val durationSecs = when {
                    dialogBinding.radioDuration15m.isChecked ->
                        ControlUiFormatter.InviteDurationOption.FIFTEEN_MINUTES.seconds
                    dialogBinding.radioDuration1d.isChecked ->
                        ControlUiFormatter.InviteDurationOption.ONE_DAY.seconds
                    else -> ControlUiFormatter.InviteDurationOption.ONE_HOUR.seconds
                }
                holder.scope.launch {
                    val lastGood =
                        (session.state.value as? SessionState.Open)?.connection?.lastGoodWallMs
                    when (
                        val res = session.createInvite(
                            rolesCsv = role,
                            maxUses = 1,
                            expiresInSecs = durationSecs,
                            requireApproval = true,
                        )
                    ) {
                        is ControlResult.Ok -> {
                            if (session.state.value is SessionState.Open) {
                                holder.pendingCreatedInvite.value = res.data
                            }
                        }
                        is ControlResult.Err -> {
                            val formatted = ControlUiFormatter.formatError(
                                ControlSession.formatError(res.kind, res.message, lastGood),
                            )
                            holder.pendingErrorNotice.value = ControlAppHolder.PendingErrorNotice(
                                kind = res.kind,
                                formatted = formatted,
                                isLockedAfterSend =
                                    res.message == ControlSession.LOCKED_AFTER_SEND_MESSAGE,
                            )
                        }
                    }
                }
            }
            .create()
        showTrackedSecureDialog(dialog)
    }

    private fun showCreatedInviteDialog(invite: CreatedInvite) {
        dismissCreatedInviteDialogOnly()
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.invite_created_title)
            .setMessage(getString(R.string.invite_key_door_warning))
            .setNeutralButton(R.string.action_close, null)
            .setNegativeButton(R.string.action_copy_invite) { _, _ ->
                ControlBiometricHelper.copyToClipboard(
                    context = this,
                    label = "oxideswarm_invite",
                    value = invite.inviteToken,
                    sensitive = true,
                )
                showToast(getString(R.string.invite_copied_toast))
            }
            .setPositiveButton(R.string.action_share_invite) { _, _ ->
                val shareIntent = Intent(Intent.ACTION_SEND).apply {
                    type = "text/plain"
                    putExtra(Intent.EXTRA_TEXT, invite.inviteToken)
                }
                startActivity(
                    Intent.createChooser(shareIntent, getString(R.string.invite_share_chooser_title)),
                )
            }
            .create()
        activeCreatedInviteDialog = dialog
        activeCreatedInviteToken = invite.inviteToken
        showTrackedSecureDialog(dialog) {
            if (activeCreatedInviteDialog === dialog) {
                activeCreatedInviteDialog = null
                activeCreatedInviteToken = null
            }
            if (holder.pendingCreatedInvite.value?.inviteToken == invite.inviteToken) {
                holder.pendingCreatedInvite.value = null
            }
        }
    }

    private fun confirmRemoveCluster() {
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.confirm_remove_cluster_title)
            .setMessage(R.string.confirm_remove_cluster_body)
            .setNegativeButton(R.string.action_cancel, null)
            .setPositiveButton(R.string.action_remove_cluster) { _, _ ->
                dismissAllDialogs()
                holder.clearVolatileUiState()
                holder.lockedPostSendNotice = null
                storageCorruptMessage = null
                session.removeCluster { keyVault.deleteAll() }
                pairingController.resetToInviteEntry()
                pairingController.setScreenLockAvailable(
                    ControlBiometricHelper.hasDeviceScreenLock(this),
                )
            }
            .create()
        showTrackedSecureDialog(dialog)
    }

    private fun lockSessionManually() {
        dismissAllDialogs()
        holder.lockNowAndClear(LockReason.MANUAL)
    }

    // =========================================================================
    // Dialog tracking, pairing polling & error helpers
    // =========================================================================

    private fun showTrackedSecureDialog(
        dialog: AlertDialog,
        onDismiss: (() -> Unit)? = null,
    ): AlertDialog {
        if (isFinishing || isDestroyed) return dialog
        activeDialogs.add(dialog)
        dialog.setOnDismissListener {
            activeDialogs.remove(dialog)
            onDismiss?.invoke()
        }
        return ControlBiometricHelper.showSecureDialog(dialog)
    }

    private fun dismissCreatedInviteDialogOnly() {
        val dlg = activeCreatedInviteDialog ?: return
        activeCreatedInviteDialog = null
        activeCreatedInviteToken = null
        activeDialogs.remove(dlg)
        try {
            dlg.setOnDismissListener(null)
            if (dlg.isShowing) {
                dlg.dismiss()
            }
        } catch (_: Exception) {
            // Ignore if window is already detached.
        }
    }

    private fun dismissAllDialogs() {
        activeCreatedInviteDialog = null
        activeCreatedInviteToken = null
        val snapshot = activeDialogs.toList()
        activeDialogs.clear()
        for (dialog in snapshot) {
            try {
                dialog.setOnDismissListener(null)
                if (dialog.isShowing) {
                    dialog.dismiss()
                }
            } catch (_: Exception) {
                // Ignore if window is already detached.
            }
        }
    }

    private fun showErrorDetailsDialog(details: String) {
        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(R.string.error_details_title)
            .setMessage(details)
            .setPositiveButton(R.string.action_close, null)
            .create()
        showTrackedSecureDialog(dialog)
    }

    private fun updatePairingPolling(state: PairingUiState) {
        if (state is PairingUiState.WaitingApproval && !state.cancelling) {
            if (pairingPollJob?.isActive != true) {
                pairingPollJob = viewScope.launch {
                    while (isActive && pairingController.state.value is PairingUiState.WaitingApproval) {
                        delay(PAIRING_POLL_INTERVAL_MS)
                        if (pairingController.state.value is PairingUiState.WaitingApproval) {
                            pairingController.pollOnce()
                        }
                    }
                }
            }
        } else {
            pairingPollJob?.cancel()
            pairingPollJob = null
        }
    }

    private fun setKeepScreenOn(keepOn: Boolean) {
        if (keepOn) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    private fun showControlError(kind: ControlErrorKind, rawMessage: String) {
        val lastGood = (session.state.value as? SessionState.Open)?.connection?.lastGoodWallMs
        val formatted = ControlUiFormatter.formatError(
            ControlSession.formatError(kind, rawMessage, lastGood),
        )
        displayControlError(
            ControlAppHolder.PendingErrorNotice(
                kind = kind,
                formatted = formatted,
                isLockedAfterSend = rawMessage == ControlSession.LOCKED_AFTER_SEND_MESSAGE,
            ),
        )
    }

    private fun displayControlError(notice: ControlAppHolder.PendingErrorNotice) {
        if (notice.isLockedAfterSend) {
            holder.lockedPostSendNotice = notice.formatted.headline
            showToast(notice.formatted.headline)
            if (session.state.value is SessionState.Locked) {
                renderTopLevel(session.state.value, pairingController.state.value)
            }
            return
        }
        if (notice.kind == ControlErrorKind.INTERNAL && session.state.value is SessionState.Open) {
            val builder = MaterialAlertDialogBuilder(this)
                .setMessage(notice.formatted.headline)
                .setPositiveButton(R.string.action_close, null)
            val details = notice.formatted.details
            if (!details.isNullOrBlank()) {
                builder.setNeutralButton(R.string.action_details) { _, _ ->
                    showErrorDetailsDialog(details)
                }
            }
            showTrackedSecureDialog(builder.create())
            return
        }
        showToast(notice.formatted.headline)
    }

    private fun showToast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_LONG).show()
    }

    companion object {
        private const val PAIRING_POLL_INTERVAL_MS: Long = 1_500L
    }
}
