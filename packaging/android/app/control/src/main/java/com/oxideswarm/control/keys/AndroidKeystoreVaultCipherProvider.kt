package com.oxideswarm.control.keys

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.security.keystore.StrongBoxUnavailableException
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.security.ProviderException
import java.security.UnrecoverableKeyException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Android Keystore cipher provider for key alias `control.owner.v1` (design 0130a §2).
 *
 * Security invariants from design 0130a §2:
 * - `minSdk` 30: uses `setUserAuthenticationParameters(0, AUTH_BIOMETRIC_STRONG or AUTH_DEVICE_CREDENTIAL)`
 *   so every encryption/decryption requires biometric or device PIN via `CryptoObject`.
 * - Does NOT call `setUnlockedDeviceRequired` (known faults on Android 12–14).
 * - Prefers StrongBox when available and falls back cleanly to TEE Keystore on both
 *   `StrongBoxUnavailableException` and plain `ProviderException`.
 */
class AndroidKeystoreVaultCipherProvider(
    private val alias: String = KeyVault.KEY_ALIAS,
) : VaultCipherProvider {
    private fun loadKeyStore(): KeyStore =
        KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }

    private fun lookupExistingKey(ks: KeyStore): SecretKey? = try {
        ks.getKey(alias, null) as? SecretKey
    } catch (e: UnrecoverableKeyException) {
        throw VaultException.KeyInvalidated(
            "Keystore key '$alias' can no longer be recovered (screen lock or biometrics changed)",
            e,
        )
    } catch (e: GeneralSecurityException) {
        throw VaultException.StorageError("Failed to read Android Keystore key '$alias'", e)
    }

    private fun getOrCreateKey(): SecretKey {
        val ks = loadKeyStore()
        val existing = lookupExistingKey(ks)
        if (existing != null) {
            return existing
        }
        return generateKey(strongBox = true)
    }

    private fun generateKey(strongBox: Boolean): SecretKey {
        val keyGenerator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        val builder = KeyGenParameterSpec.Builder(
            alias,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setUserAuthenticationRequired(true)
            .setUserAuthenticationParameters(
                0,
                KeyProperties.AUTH_BIOMETRIC_STRONG or KeyProperties.AUTH_DEVICE_CREDENTIAL,
            )
            .setInvalidatedByBiometricEnrollment(true)
        if (strongBox) {
            builder.setIsStrongBoxBacked(true)
        }
        return try {
            keyGenerator.init(builder.build())
            keyGenerator.generateKey()
        } catch (e: StrongBoxUnavailableException) {
            if (strongBox) {
                generateKey(strongBox = false)
            } else {
                throw VaultException.StorageError("StrongBox unavailable and TEE fallback failed", e)
            }
        } catch (e: ProviderException) {
            if (strongBox) {
                generateKey(strongBox = false)
            } else {
                throw VaultException.StorageError(
                    "Android Keystore provider failed while generating key '$alias'",
                    e,
                )
            }
        } catch (e: GeneralSecurityException) {
            throw VaultException.StorageError("Failed to generate Android Keystore key '$alias'", e)
        }
    }

    override fun createEncryptCipher(): Cipher {
        val key = getOrCreateKey()
        val cipher = Cipher.getInstance(AES_GCM_NO_PADDING)
        try {
            cipher.init(Cipher.ENCRYPT_MODE, key)
        } catch (e: KeyPermanentlyInvalidatedException) {
            throw VaultException.KeyInvalidated(
                "Keystore key was permanently invalidated (screen lock or biometrics changed)",
                e,
            )
        } catch (e: GeneralSecurityException) {
            throw VaultException.StorageError("Failed to initialize encrypt cipher", e)
        }
        return cipher
    }

    override fun createDecryptCipher(iv: ByteArray): Cipher {
        val ks = loadKeyStore()
        val key = lookupExistingKey(ks)
            ?: throw VaultException.KeyInvalidated("Keystore key '$alias' is missing")
        val cipher = Cipher.getInstance(AES_GCM_NO_PADDING)
        try {
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, iv))
        } catch (e: KeyPermanentlyInvalidatedException) {
            throw VaultException.KeyInvalidated(
                "Keystore key was permanently invalidated (screen lock or biometrics changed)",
                e,
            )
        } catch (e: GeneralSecurityException) {
            throw VaultException.StorageError("Failed to initialize decrypt cipher", e)
        }
        return cipher
    }

    override fun deleteKey() {
        try {
            val ks = loadKeyStore()
            if (ks.containsAlias(alias)) {
                ks.deleteEntry(alias)
            }
        } catch (_: Exception) {
            // Best-effort cleanup; caller also removes owner_key.bin.
        }
    }

    companion object {
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val AES_GCM_NO_PADDING = "AES/GCM/NoPadding"
        private const val GCM_TAG_BITS = 128
    }
}
