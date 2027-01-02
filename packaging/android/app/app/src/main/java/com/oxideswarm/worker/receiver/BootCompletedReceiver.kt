package com.oxideswarm.worker.receiver

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import com.oxideswarm.worker.service.OxideWorkerService
import com.oxideswarm.worker.settings.WorkerSettings
import com.oxideswarm.worker.util.SystemInfoHelper

class BootCompletedReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action
        Log.i(TAG, "BootCompletedReceiver received action: $action")

        if (action == Intent.ACTION_BOOT_COMPLETED ||
            action == Intent.ACTION_LOCKED_BOOT_COMPLETED ||
            action == Intent.ACTION_MY_PACKAGE_REPLACED ||
            action == "android.intent.action.QUICKBOOT_POWERON" ||
            action == "com.htc.intent.action.QUICKBOOT_POWERON"
        ) {
            val settings = WorkerSettings.fromContext(context).load(
                defaultWorkerName = SystemInfoHelper.getDefaultWorkerName(),
                defaultCores = SystemInfoHelper.getAvailableCores(),
                defaultRamMb = SystemInfoHelper.getTotalRamMb(context)
            )

            if (!settings.autoStartOnBoot) {
                Log.i(TAG, "Auto-start on boot is disabled in preferences; skipping service start")
                return
            }

            if (!settings.hasTarget()) {
                Log.i(TAG, "No master address or P2P ticket saved; skipping auto-start on boot")
                return
            }

            Log.i(TAG, "Auto-starting OxideWorkerService on boot (${settings.redactedTarget()})")
            try {
                OxideWorkerService.startService(context)
            } catch (e: Exception) {
                Log.e(TAG, "Failed to start OxideWorkerService on boot", e)
            }
        }
    }

    companion object {
        private const val TAG = "BootCompletedReceiver"
        const val PREFS_NAME = WorkerSettings.PREFS_NAME
        const val SECRET_PREFS_NAME = WorkerSettings.SECRET_PREFS_NAME

        fun loadClusterSecret(storageContext: Context): String? =
            WorkerSettings.fromContext(storageContext).loadClusterSecret()

        fun saveClusterSecret(storageContext: Context, secret: String?) =
            WorkerSettings.fromContext(storageContext).saveClusterSecret(secret)
    }
}
