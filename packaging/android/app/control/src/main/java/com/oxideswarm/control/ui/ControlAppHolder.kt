package com.oxideswarm.control.ui

import android.content.Context
import com.oxideswarm.control.R
import com.oxideswarm.control.bridge.JniControlApi
import com.oxideswarm.control.keys.ClusterStore
import com.oxideswarm.control.keys.ClusterStoreCorruptException
import com.oxideswarm.control.keys.KeyVault
import com.oxideswarm.control.session.AndroidControlClock
import com.oxideswarm.control.session.ControlSession
import com.oxideswarm.control.session.LockReason
import com.oxideswarm.control.session.SessionState
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob

/**
 * Process-scoped holder keeping [ControlSession], [PairingController], and transient non-secret
 * UI drafts alive across Android Activity configuration changes (screen rotation, dark-mode
 * switch, multi-window resize) without adding extra lifecycle dependencies (design 0130a §1).
 *
 * Security invariants:
 * - Never holds raw private keys (only the short public master fingerprint while unlocked).
 * - [clearVolatileUiState] wipes the cached fingerprint and any request-code drafts whenever the
 *   session locks, screens off, backgrounds past 5 minutes, or removes the cluster.
 */
internal class ControlAppHolder private constructor(appContext: Context) {
    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    val clock = AndroidControlClock()
    val keyVault = KeyVault(appContext.noBackupFilesDir)
    val clusterStore = ClusterStore(appContext.noBackupFilesDir)
    val session = ControlSession(
        api = JniControlApi(),
        clusterStore = clusterStore,
        clock = clock,
        scope = scope,
    )
    val pairingController = PairingController(session)

    var initialized: Boolean = false
    var selectedTabId: Int = R.id.tab_cluster
    var pinnedMasterFingerprint: String? = null
    var storageCorruptMessage: String? = null
    val requestCodeDrafts: MutableMap<String, String> = mutableMapOf()

    fun ensureInitialized(hasDeviceScreenLock: Boolean) {
        if (initialized) return
        initialized = true
        storageCorruptMessage = null
        try {
            val initial = session.initialize()
            if (initial is SessionState.NoCluster) {
                pairingController.setScreenLockAvailable(hasDeviceScreenLock)
            }
        } catch (e: ClusterStoreCorruptException) {
            storageCorruptMessage = e.message
        }
    }

    fun clearVolatileUiState() {
        pinnedMasterFingerprint = null
        requestCodeDrafts.clear()
    }

    fun lockNowAndClear(reason: LockReason) {
        clearVolatileUiState()
        session.lockNow(reason)
    }

    companion object {
        @Volatile
        private var instance: ControlAppHolder? = null

        fun getOrCreate(context: Context): ControlAppHolder {
            val appCtx = context.applicationContext
            return instance ?: synchronized(this) {
                instance ?: ControlAppHolder(appCtx).also { instance = it }
            }
        }
    }
}
