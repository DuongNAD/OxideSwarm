package com.oxideswarm.control.keys

import com.oxideswarm.control.api.UnlockedKeyMaterial
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.security.GeneralSecurityException
import java.util.UUID
import javax.crypto.Cipher

/**
 * Failure modes surfaced by [KeyVault] (design 0130a §2).
 *
 * A corrupt or unreadable `owner_key.bin` is NEVER silently replaced.
 */
sealed class VaultException(message: String, cause: Throwable? = null) : Exception(message, cause) {
    class NotFound(message: String) : VaultException(message)
    class Corrupt(message: String, cause: Throwable? = null) : VaultException(message, cause)
    class KeyInvalidated(message: String, cause: Throwable? = null) : VaultException(message, cause)
    class StorageError(message: String, cause: Throwable? = null) : VaultException(message, cause)
}

/**
 * Provider of AES-256-GCM [Cipher] instances backed by Android Keystore on-device or an
 * in-memory AES-256 key during JVM tests.
 */
interface VaultCipherProvider {
    /**
     * Returns an initialized `Cipher.ENCRYPT_MODE` AES-256-GCM cipher (creating the key if absent).
     * On Android, pass this cipher inside `BiometricPrompt.CryptoObject` before calling
     * [KeyVault.saveWithCipher].
     */
    fun createEncryptCipher(): Cipher

    /**
     * Returns an initialized `Cipher.DECRYPT_MODE` AES-256-GCM cipher bound to [iv].
     * On Android, pass this cipher inside `BiometricPrompt.CryptoObject` before calling
     * [KeyVault.loadWithCipher].
     */
    fun createDecryptCipher(iv: ByteArray): Cipher

    /** Deletes the backing key material from the keystore if present. */
    fun deleteKey()
}

/**
 * Encrypted storage for `noBackupFilesDir/owner_key.bin` (design 0130a §2).
 *
 * File format (`[1 B format=0x01][12 B IV][ciphertext + 16 B GCM tag]`):
 * plaintext is exactly 64 bytes = `32 B owner private key || 32 B pinned master public key`.
 * The pinned master key comes exclusively from this encrypted file, never from `cluster.json`.
 */
class KeyVault(
    private val baseDir: File,
    private val cipherProvider: VaultCipherProvider,
) {
    constructor(baseDir: File) : this(baseDir, AndroidKeystoreVaultCipherProvider())
    private val keyFile: File
        get() = File(baseDir, OWNER_KEY_FILE)

    fun hasKeyFile(): Boolean = keyFile.isFile

    /**
     * Prepares an `ENCRYPT_MODE` cipher for `BiometricPrompt.CryptoObject` before pairing.
     * Refuses to proceed silently if an unreadable/corrupt `owner_key.bin` already sits on disk.
     */
    fun prepareEncryptCipher(allowOverwriteExisting: Boolean = false): Cipher {
        if (!allowOverwriteExisting && keyFile.exists()) {
            // Verify existing file has at least valid framing; if corrupt, refuse silent overwrite.
            readFramedBlob()
        }
        return cipherProvider.createEncryptCipher()
    }

    /**
     * Reads the header and IV from `owner_key.bin` and prepares a `DECRYPT_MODE` cipher for
     * `BiometricPrompt.CryptoObject`.
     */
    fun prepareDecryptCipher(): Cipher {
        val blob = readFramedBlob()
        return cipherProvider.createDecryptCipher(blob.iv)
    }

    /**
     * Encrypts [privateKey] (32 B) and [pinnedMasterKeyHex] (64 hex chars = 32 B) with the
     * user-authenticated [cipher] and persists `owner_key.bin` via write -> fsync -> rename.
     */
    fun saveWithCipher(
        cipher: Cipher,
        privateKey: ByteArray,
        pinnedMasterKeyHex: String,
    ) {
        if (privateKey.size != KEY_LEN) {
            throw IllegalArgumentException("privateKey must be $KEY_LEN bytes, got ${privateKey.size}")
        }
        val masterBytes = decodeHex32(pinnedMasterKeyHex)
        val iv = cipher.iv
        if (iv == null || iv.size != IV_LEN) {
            throw VaultException.StorageError("cipher did not provide a $IV_LEN-byte GCM IV")
        }
        val plaintext = ByteArray(PLAINTEXT_LEN)
        try {
            System.arraycopy(privateKey, 0, plaintext, 0, KEY_LEN)
            System.arraycopy(masterBytes, 0, plaintext, KEY_LEN, KEY_LEN)
            val ciphertext = try {
                cipher.doFinal(plaintext)
            } catch (e: GeneralSecurityException) {
                throw VaultException.StorageError("Failed to encrypt owner key material", e)
            }
            val framed = ByteArray(1 + IV_LEN + ciphertext.size)
            framed[0] = FORMAT_VERSION
            System.arraycopy(iv, 0, framed, 1, IV_LEN)
            System.arraycopy(ciphertext, 0, framed, 1 + IV_LEN, ciphertext.size)
            writeAtomicSyncRename(keyFile, framed)
        } finally {
            plaintext.fill(0)
            masterBytes.fill(0)
        }
    }

    /**
     * Decrypts `owner_key.bin` with the user-authenticated [cipher] and returns both the owner's
     * 32-byte private key and the pinned 32-byte master public key hex.
     */
    fun loadWithCipher(cipher: Cipher): UnlockedKeyMaterial {
        val blob = readFramedBlob()
        val plaintext = try {
            cipher.doFinal(blob.ciphertext)
        } catch (e: GeneralSecurityException) {
            throw VaultException.Corrupt("Failed to decrypt or authenticate owner_key.bin", e)
        }
        try {
            if (plaintext.size != PLAINTEXT_LEN) {
                throw VaultException.Corrupt(
                    "Decrypted owner_key.bin had unexpected length ${plaintext.size} (expected $PLAINTEXT_LEN)",
                )
            }
            val privKey = plaintext.copyOfRange(0, KEY_LEN)
            val masterPub = plaintext.copyOfRange(KEY_LEN, PLAINTEXT_LEN)
            val masterHex = encodeHex(masterPub)
            masterPub.fill(0)
            return UnlockedKeyMaterial(
                privateKey = privKey,
                pinnedMasterKeyHex = masterHex,
            )
        } finally {
            plaintext.fill(0)
        }
    }

    /**
     * Removes `owner_key.bin` and deletes the Android Keystore key alias `control.owner.v1`.
     */
    fun deleteAll() {
        if (keyFile.exists()) {
            keyFile.delete()
        }
        cipherProvider.deleteKey()
    }

    private class FramedBlob(
        val iv: ByteArray,
        val ciphertext: ByteArray,
    )

    private fun readFramedBlob(): FramedBlob {
        if (!keyFile.exists()) {
            throw VaultException.NotFound("owner_key.bin does not exist")
        }
        if (!keyFile.isFile) {
            throw VaultException.Corrupt("owner_key.bin is not a regular file")
        }
        val length = keyFile.length()
        if (length < MIN_FILE_LEN || length > MAX_FILE_LEN) {
            throw VaultException.Corrupt(
                "owner_key.bin has invalid size $length bytes (expected $MIN_FILE_LEN..$MAX_FILE_LEN)",
            )
        }
        val raw = try {
            keyFile.readBytes()
        } catch (e: IOException) {
            throw VaultException.Corrupt("Could not read owner_key.bin", e)
        }
        if (raw.size < MIN_FILE_LEN) {
            throw VaultException.Corrupt("owner_key.bin is truncated (${raw.size} bytes)")
        }
        val version = raw[0]
        if (version != FORMAT_VERSION) {
            throw VaultException.Corrupt("Unsupported owner_key.bin format version: $version")
        }
        val iv = raw.copyOfRange(1, 1 + IV_LEN)
        val ciphertext = raw.copyOfRange(1 + IV_LEN, raw.size)
        return FramedBlob(iv = iv, ciphertext = ciphertext)
    }

    companion object {
        const val OWNER_KEY_FILE: String = "owner_key.bin"
        const val KEY_ALIAS: String = "control.owner.v1"
        const val FORMAT_VERSION: Byte = 1
        const val KEY_LEN: Int = 32
        const val PLAINTEXT_LEN: Int = 64
        const val IV_LEN: Int = 12
        const val GCM_TAG_LEN: Int = 16
        const val MIN_FILE_LEN: Int = 1 + IV_LEN + PLAINTEXT_LEN + GCM_TAG_LEN
        const val MAX_FILE_LEN: Int = 4096

        internal fun writeAtomicSyncRename(target: File, bytes: ByteArray) {
            val parent = target.parentFile
                ?: throw VaultException.StorageError("Target file has no parent directory: ${target.path}")
            if (!parent.exists() && !parent.mkdirs()) {
                throw VaultException.StorageError("Failed to create directory: ${parent.path}")
            }
            val tmp = File(parent, ".${target.name}.${UUID.randomUUID()}.tmp")
            try {
                FileOutputStream(tmp).use { out ->
                    out.write(bytes)
                    out.flush()
                    out.fd.sync()
                }
                if (!tmp.renameTo(target)) {
                    throw IOException("Failed to rename ${tmp.name} to ${target.name}")
                }
            } catch (e: IOException) {
                tmp.delete()
                throw VaultException.StorageError("Failed to write ${target.name}", e)
            }
        }

        internal fun decodeHex32(hex: String): ByteArray {
            val clean = hex.trim()
            if (clean.length != KEY_LEN * 2) {
                throw IllegalArgumentException("Expected 64 hex chars for master public key, got ${clean.length}")
            }
            val out = ByteArray(KEY_LEN)
            for (i in 0 until KEY_LEN) {
                val hi = Character.digit(clean[i * 2], 16)
                val lo = Character.digit(clean[i * 2 + 1], 16)
                if (hi < 0 || lo < 0) {
                    throw IllegalArgumentException("Invalid hex character in master public key")
                }
                out[i] = ((hi shl 4) or lo).toByte()
            }
            return out
        }

        internal fun encodeHex(bytes: ByteArray): String {
            val digits = "0123456789abcdef"
            val sb = StringBuilder(bytes.size * 2)
            for (b in bytes) {
                val v = b.toInt() and 0xFF
                sb.append(digits[v ushr 4])
                sb.append(digits[v and 0x0F])
            }
            return sb.toString()
        }
    }
}
