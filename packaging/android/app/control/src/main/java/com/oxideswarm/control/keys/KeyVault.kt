package com.oxideswarm.control.keys

import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.session.ControlClock
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.security.GeneralSecurityException
import java.security.ProviderException
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher

/**
 * Failure modes surfaced by [KeyVault] (design 0130a §2).
 *
 * - [AlreadyExists]: an existing `owner_key.bin` is present and caller did not explicitly request
 *   overwrite (`allowOverwriteExisting = true`).
 * - [Corrupt]: `owner_key.bin` failed framing/length checks or AES-GCM authentication tag
 *   verification (`AEADBadTagException`). Never silently overwritten.
 * - [AuthRequired]: the keystore cipher could not be used (e.g., biometric/PIN confirmation did
 *   not complete or timed out). The file is NOT corrupt; ask the user to try again.
 * - [KeyInvalidated]: the Android Keystore key was permanently invalidated or cannot be recovered.
 * - [StorageError]: disk I/O or keystore provisioning failure.
 */
sealed class VaultException(message: String, cause: Throwable? = null) : Exception(message, cause) {
    class NotFound(message: String) : VaultException(message)
    class AlreadyExists(message: String) : VaultException(message)
    class Corrupt(message: String, cause: Throwable? = null) : VaultException(message, cause)
    class AuthRequired(message: String, cause: Throwable? = null) : VaultException(message, cause)
    class KeyInvalidated(message: String, cause: Throwable? = null) : VaultException(message, cause)
    class StorageError(message: String, cause: Throwable? = null) : VaultException(message, cause)
}

/**
 * Single-use, time-bounded proof that the owner just re-authenticated with biometrics/PIN and
 * successfully decrypted `owner_key.bin` (design 0130a §3).
 *
 * Its constructor is private: the only way to obtain an instance is by decrypting `owner_key.bin`
 * through [KeyVault.confirmOwner]. Each confirmation can be consumed at most once and expires
 * after [VALIDITY_MS] (60 s on the monotonic elapsed-realtime clock).
 */
class OwnerConfirmation private constructor(
    val confirmedAtElapsedMs: Long,
    val pinnedMasterKeyHex: String,
) {
    private val consumed = AtomicBoolean(false)

    fun isUsed(): Boolean = consumed.get()

    fun isExpired(nowElapsedMs: Long): Boolean {
        val age = nowElapsedMs - confirmedAtElapsedMs
        return age < 0L || age > VALIDITY_MS
    }

    /**
     * Atomically consumes this confirmation if unused and within [VALIDITY_MS].
     * Returns `false` if already spent or expired.
     */
    internal fun tryConsume(nowElapsedMs: Long): Boolean {
        if (isExpired(nowElapsedMs)) {
            return false
        }
        return consumed.compareAndSet(false, true)
    }

    companion object {
        const val VALIDITY_MS: Long = 60_000L

        internal fun createByDecrypting(
            vault: KeyVault,
            cipher: Cipher,
            clock: ControlClock,
        ): OwnerConfirmation {
            val unlocked = vault.loadWithCipher(cipher)
            return try {
                OwnerConfirmation(
                    confirmedAtElapsedMs = clock.elapsedRealtimeMs(),
                    pinnedMasterKeyHex = unlocked.pinnedMasterKeyHex,
                )
            } finally {
                unlocked.wipe()
            }
        }
    }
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
     * [KeyVault.loadWithCipher] or [KeyVault.confirmOwner].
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
     *
     * Refuses to proceed whenever `owner_key.bin` already exists on disk (throwing
     * [VaultException.Corrupt] if malformed or [VaultException.AlreadyExists] if intact), unless
     * the caller explicitly sets [allowOverwriteExisting] to `true`.
     */
    fun prepareEncryptCipher(allowOverwriteExisting: Boolean = false): Cipher {
        guardOverwrite(allowOverwriteExisting)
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
     *
     * Refuses to overwrite an existing `owner_key.bin` (whether whole or broken) unless
     * [allowOverwriteExisting] is explicitly `true`.
     */
    fun saveWithCipher(
        cipher: Cipher,
        privateKey: ByteArray,
        pinnedMasterKeyHex: String,
        allowOverwriteExisting: Boolean = false,
    ) {
        if (privateKey.size != KEY_LEN) {
            throw IllegalArgumentException("privateKey must be $KEY_LEN bytes, got ${privateKey.size}")
        }
        guardOverwrite(allowOverwriteExisting)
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
                throw mapCipherSecurityFailure("encrypt", e)
            } catch (e: ProviderException) {
                throw mapCipherProviderFailure("encrypt", e)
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
     *
     * Only an AES-GCM tag mismatch ([AEADBadTagException]) or wrong decrypted length throws
     * [VaultException.Corrupt]; unauthenticated cipher usage or other security/provider errors
     * throw [VaultException.AuthRequired] (or [VaultException.KeyInvalidated]) so the user is
     * asked to try again instead of deleting a good key.
     */
    fun loadWithCipher(cipher: Cipher): UnlockedKeyMaterial {
        val blob = readFramedBlob()
        val plaintext = try {
            cipher.doFinal(blob.ciphertext)
        } catch (e: AEADBadTagException) {
            throw VaultException.Corrupt("owner_key.bin failed GCM tag verification", e)
        } catch (e: GeneralSecurityException) {
            throw mapCipherSecurityFailure("decrypt", e)
        } catch (e: ProviderException) {
            throw mapCipherProviderFailure("decrypt", e)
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
     * Performs a fresh decryption of `owner_key.bin` with the user-authenticated [cipher], wipes
     * the decrypted private key immediately, and issues a single-use [OwnerConfirmation] valid for
     * 60 s on [clock] (design 0130a §3).
     */
    fun confirmOwner(cipher: Cipher, clock: ControlClock): OwnerConfirmation =
        OwnerConfirmation.createByDecrypting(this, cipher, clock)

    /**
     * Removes `owner_key.bin` and deletes the Android Keystore key alias `control.owner.v1`.
     */
    fun deleteAll() {
        if (keyFile.exists()) {
            keyFile.delete()
        }
        cipherProvider.deleteKey()
    }

    private fun guardOverwrite(allowOverwriteExisting: Boolean) {
        if (!allowOverwriteExisting && keyFile.exists()) {
            // Check framing first so a broken file reports Corrupt while a whole file reports AlreadyExists.
            readFramedBlob()
            throw VaultException.AlreadyExists(
                "owner_key.bin already exists; explicit confirmation is required to replace it",
            )
        }
    }

    private fun mapCipherSecurityFailure(op: String, e: GeneralSecurityException): VaultException {
        if (e::class.java.simpleName == "KeyPermanentlyInvalidatedException") {
            return VaultException.KeyInvalidated(
                "Keystore key was permanently invalidated while attempting to $op owner_key.bin",
                e,
            )
        }
        return VaultException.AuthRequired(
            "Biometric or PIN confirmation did not complete while attempting to $op owner_key.bin; try again",
            e,
        )
    }

    private fun mapCipherProviderFailure(op: String, e: ProviderException): VaultException {
        val causeName = e.cause?.javaClass?.simpleName
        if (causeName == "KeyPermanentlyInvalidatedException") {
            return VaultException.KeyInvalidated(
                "Keystore key was permanently invalidated while attempting to $op owner_key.bin",
                e,
            )
        }
        return VaultException.AuthRequired(
            "Keystore authentication did not complete while attempting to $op owner_key.bin; try again",
            e,
        )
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
