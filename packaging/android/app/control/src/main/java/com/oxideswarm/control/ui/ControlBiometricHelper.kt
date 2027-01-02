package com.oxideswarm.control.ui

import android.app.KeyguardManager
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.PersistableBundle
import android.view.WindowManager
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.core.content.ContextCompat
import javax.crypto.Cipher

/**
 * Android platform helpers for OxideSwarm Control (design 0130a §2, §3, §5):
 * - Biometric/PIN prompt with `CryptoObject` and NO negative button (`DEVICE_CREDENTIAL` allowed).
 * - Screen-lock availability check (`KeyguardManager.isDeviceSecure`).
 * - `FLAG_SECURE` applied to every dialog window.
 * - Clipboard read-once-and-clear (for pasting invites) and sensitive-marked copy (for sharing invites).
 */
object ControlBiometricHelper {
    private const val LEGACY_EXTRA_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"

    fun hasDeviceScreenLock(context: Context): Boolean {
        val km = context.getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager
        return km?.isDeviceSecure == true
    }

    /**
     * Launches a `BiometricPrompt` bound to [cipher] (`AUTH_BIOMETRIC_STRONG or DEVICE_CREDENTIAL`).
     *
     * Design 0130a §2: a prompt allowing `DEVICE_CREDENTIAL` must NOT set a negative button.
     */
    fun authenticateWithCipher(
        activity: AppCompatActivity,
        title: String,
        subtitle: String,
        cipher: Cipher,
        onSucceeded: (Cipher) -> Unit,
        onFailedOrCancelled: (String?) -> Unit,
    ) {
        val executor = ContextCompat.getMainExecutor(activity)
        val callback = object : BiometricPrompt.AuthenticationCallback() {
            override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                val authedCipher = result.cryptoObject?.cipher
                if (authedCipher != null) {
                    onSucceeded(authedCipher)
                } else {
                    onFailedOrCancelled(null)
                }
            }

            override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                val cancelled = errorCode == BiometricPrompt.ERROR_USER_CANCELED ||
                    errorCode == BiometricPrompt.ERROR_CANCELED ||
                    errorCode == BiometricPrompt.ERROR_NEGATIVE_BUTTON
                onFailedOrCancelled(if (cancelled) null else errString.toString())
            }
        }
        val prompt = BiometricPrompt(activity, executor, callback)
        val info = BiometricPrompt.PromptInfo.Builder()
            .setTitle(title)
            .setSubtitle(subtitle)
            .setAllowedAuthenticators(
                BiometricManager.Authenticators.BIOMETRIC_STRONG or
                    BiometricManager.Authenticators.DEVICE_CREDENTIAL,
            )
            .build()
        prompt.authenticate(info, BiometricPrompt.CryptoObject(cipher))
    }

    /**
     * Applies `FLAG_SECURE` to [dialog]'s window before displaying it so every window in the app
     * blocks screenshots and recent-apps previews (design 0130a §5).
     */
    fun showSecureDialog(dialog: AlertDialog): AlertDialog {
        dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        dialog.show()
        dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        return dialog
    }

    /**
     * Reads plain text from the system clipboard once and immediately clears the clipboard so an
     * invite token does not linger (design 0130a §5 Pairing step 1).
     */
    fun readClipboardOnceAndClear(context: Context): String? {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            ?: return null
        val clip = cm.primaryClip ?: return null
        if (clip.itemCount <= 0) return null
        val text = clip.getItemAt(0)?.coerceToText(context)?.toString()?.trim()
        cm.clearPrimaryClip()
        return text?.takeIf { it.isNotEmpty() }
    }

    /**
     * Copies [value] to the clipboard, marking it sensitive on Android 11+ when [sensitive] is true
     * (design 0130a §5 Members "Invite a machine").
     */
    fun copyToClipboard(context: Context, label: String, value: String, sensitive: Boolean) {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            ?: return
        val clip = ClipData.newPlainText(label, value)
        if (sensitive) {
            val extras = PersistableBundle().apply {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
                } else {
                    putBoolean(LEGACY_EXTRA_IS_SENSITIVE, true)
                }
            }
            clip.description.extras = extras
        }
        cm.setPrimaryClip(clip)
    }
}
