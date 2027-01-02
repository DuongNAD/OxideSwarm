package com.oxideswarm.control.keys

import com.oxideswarm.control.api.ClusterProfile
import com.oxideswarm.control.api.ControlFormatting
import com.oxideswarm.control.api.HandoverUpdate
import com.oxideswarm.control.session.ControlClock
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.security.AlgorithmParameters
import java.security.Key
import java.security.ProviderException
import java.security.SecureRandom
import java.security.spec.AlgorithmParameterSpec
import javax.crypto.Cipher
import javax.crypto.CipherSpi
import javax.crypto.IllegalBlockSizeException
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * JVM unit tests for [KeyVault], [OwnerConfirmation], [ClusterStore], and [ControlFormatting]
 * (design 0130a §2, §3 & §6).
 */
class KeyVaultAndClusterStoreTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

    private class TestClock(
        var elapsedMs: Long = 10_000L,
        var wallMs: Long = 1_767_225_600_000L,
    ) : ControlClock {
        override fun elapsedRealtimeMs(): Long = elapsedMs
        override fun wallClockMs(): Long = wallMs
    }

    /**
     * Pure-JVM AES-256-GCM provider exercising the exact same cipher/IV/GCM framing as
     * [AndroidKeystoreVaultCipherProvider] without Android Keystore.
     */
    private class InMemoryAesGcmCipherProvider : VaultCipherProvider {
        private val rng = SecureRandom()
        var secretKey: SecretKey? = null
        var deleteCount: Int = 0

        private fun getOrCreateKey(): SecretKey {
            val existing = secretKey
            if (existing != null) return existing
            val gen = KeyGenerator.getInstance("AES")
            gen.init(256, rng)
            val created = gen.generateKey()
            secretKey = created
            return created
        }

        override fun createEncryptCipher(): Cipher {
            val key = getOrCreateKey()
            val iv = ByteArray(KeyVault.IV_LEN).also(rng::nextBytes)
            return Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.ENCRYPT_MODE, key, GCMParameterSpec(128, iv))
            }
        }

        override fun createDecryptCipher(iv: ByteArray): Cipher {
            val key = secretKey ?: throw VaultException.KeyInvalidated("test key missing")
            return Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, iv))
            }
        }

        override fun deleteKey() {
            secretKey = null
            deleteCount += 1
        }
    }

    /**
     * Stub [Cipher] whose `doFinal` throws a caller-supplied exception (simulating Android
     * Keystore rejecting an unauthenticated cipher use with `UserNotAuthenticatedException` /
     * `IllegalBlockSizeException` / `ProviderException`).
     */
    private class FailingDoFinalCipher(
        private val onDoFinal: () -> Nothing,
    ) : Cipher(
        object : CipherSpi() {
            override fun engineSetMode(mode: String?) = Unit
            override fun engineSetPadding(padding: String?) = Unit
            override fun engineGetBlockSize(): Int = 16
            override fun engineGetOutputSize(inputLen: Int): Int = inputLen
            override fun engineGetIV(): ByteArray = ByteArray(KeyVault.IV_LEN)
            override fun engineGetParameters(): AlgorithmParameters? = null
            override fun engineInit(opmode: Int, key: Key?, random: SecureRandom?) = Unit
            override fun engineInit(opmode: Int, key: Key?, params: AlgorithmParameterSpec?, random: SecureRandom?) = Unit
            override fun engineInit(opmode: Int, key: Key?, params: AlgorithmParameters?, random: SecureRandom?) = Unit
            override fun engineUpdate(input: ByteArray?, inputOffset: Int, inputLen: Int): ByteArray = ByteArray(0)
            override fun engineUpdate(input: ByteArray?, inputOffset: Int, inputLen: Int, output: ByteArray?, outputOffset: Int): Int = 0
            override fun engineDoFinal(input: ByteArray?, inputOffset: Int, inputLen: Int): ByteArray = onDoFinal()
            override fun engineDoFinal(input: ByteArray?, inputOffset: Int, inputLen: Int, output: ByteArray?, outputOffset: Int): Int = onDoFinal()
        },
        Cipher.getInstance("AES/GCM/NoPadding").provider,
        "AES/GCM/NoPadding",
    ) {
        init {
            init(DECRYPT_MODE, KeyGenerator.getInstance("AES").apply { init(256) }.generateKey())
        }
    }

    @Test
    fun keyVaultRoundTripAndWipe() {
        val dir = tempFolder.newFolder("vault")
        val provider = InMemoryAesGcmCipherProvider()
        val vault = KeyVault(dir, provider)

        assertFalse(vault.hasKeyFile())
        val privKey = ByteArray(32) { (it * 3 + 5).toByte() }
        val masterHex = "ab".repeat(32)

        val encCipher = vault.prepareEncryptCipher()
        vault.saveWithCipher(encCipher, privKey, masterHex)
        assertTrue(vault.hasKeyFile())

        val keyFile = File(dir, KeyVault.OWNER_KEY_FILE)
        val raw = keyFile.readBytes()
        assertEquals(KeyVault.FORMAT_VERSION, raw[0])
        assertEquals(KeyVault.MIN_FILE_LEN, raw.size)

        val decCipher = vault.prepareDecryptCipher()
        val unlocked = vault.loadWithCipher(decCipher)
        assertArrayEquals(privKey, unlocked.privateKey)
        assertEquals(masterHex, unlocked.pinnedMasterKeyHex)

        unlocked.wipe()
        assertArrayEquals(ByteArray(32), unlocked.privateKey)

        vault.deleteAll()
        assertFalse(vault.hasKeyFile())
        assertEquals(1, provider.deleteCount)
    }

    @Test
    fun keyVaultRefusesToOverwriteWholeKeyFileUnlessExplicitlyAllowed() {
        val dir = tempFolder.newFolder("vault-whole-overwrite")
        val provider = InMemoryAesGcmCipherProvider()
        val vault = KeyVault(dir, provider)
        val keyFile = File(dir, KeyVault.OWNER_KEY_FILE)

        val origPriv = ByteArray(32) { (it + 7).toByte() }
        val origMaster = "11".repeat(32)
        vault.saveWithCipher(vault.prepareEncryptCipher(), origPriv, origMaster)
        val originalBytes = keyFile.readBytes()

        // 1. Default prepareEncryptCipher() MUST refuse when an intact file already exists.
        try {
            vault.prepareEncryptCipher()
            fail("Expected VaultException.AlreadyExists for whole owner_key.bin")
        } catch (_: VaultException.AlreadyExists) {
            // expected
        }
        assertArrayEquals(originalBytes, keyFile.readBytes())

        // 2. Default saveWithCipher() MUST ALSO refuse even if caller already holds a cipher.
        val rogueCipher = provider.createEncryptCipher()
        try {
            vault.saveWithCipher(rogueCipher, ByteArray(32) { 9 }, "99".repeat(32))
            fail("Expected VaultException.AlreadyExists in saveWithCipher for whole owner_key.bin")
        } catch (_: VaultException.AlreadyExists) {
            // expected
        }
        assertArrayEquals(originalBytes, keyFile.readBytes())

        // Original key material is still completely intact.
        val stillOrig = vault.loadWithCipher(vault.prepareDecryptCipher())
        assertArrayEquals(origPriv, stillOrig.privateKey)
        assertEquals(origMaster, stillOrig.pinnedMasterKeyHex)
        stillOrig.wipe()

        // 3. Explicit allowOverwriteExisting = true succeeds and replaces the key.
        val replacementPriv = ByteArray(32) { (it + 42).toByte() }
        val replacementMaster = "cc".repeat(32)
        val overwriteCipher = vault.prepareEncryptCipher(allowOverwriteExisting = true)
        vault.saveWithCipher(
            cipher = overwriteCipher,
            privateKey = replacementPriv,
            pinnedMasterKeyHex = replacementMaster,
            allowOverwriteExisting = true,
        )
        val replaced = vault.loadWithCipher(vault.prepareDecryptCipher())
        assertArrayEquals(replacementPriv, replaced.privateKey)
        assertEquals(replacementMaster, replaced.pinnedMasterKeyHex)
        replaced.wipe()
    }

    @Test
    fun keyVaultDistinguishesCorruptFromUnauthenticatedCipherUse() {
        val dir = tempFolder.newFolder("vault-auth-vs-corrupt")
        val provider = InMemoryAesGcmCipherProvider()
        val vault = KeyVault(dir, provider)
        val keyFile = File(dir, KeyVault.OWNER_KEY_FILE)

        val priv = ByteArray(32) { 5 }
        val master = "33".repeat(32)
        vault.saveWithCipher(vault.prepareEncryptCipher(), priv, master)

        // 1. Unauthenticated cipher (IllegalBlockSizeException) -> AuthRequired, NOT Corrupt!
        val unauthCipher = FailingDoFinalCipher {
            throw IllegalBlockSizeException("user not authenticated")
        }
        try {
            vault.loadWithCipher(unauthCipher)
            fail("Expected VaultException.AuthRequired")
        } catch (e: VaultException) {
            assertTrue("Expected AuthRequired, got ${e::class.java.simpleName}", e is VaultException.AuthRequired)
            assertFalse("Unauthenticated cipher must NOT look Corrupt", e is VaultException.Corrupt)
        }

        // 2. Keystore ProviderException during decrypt -> AuthRequired, NOT Corrupt!
        val providerErrCipher = FailingDoFinalCipher {
            throw ProviderException("keystore auth failed")
        }
        try {
            vault.loadWithCipher(providerErrCipher)
            fail("Expected VaultException.AuthRequired")
        } catch (e: VaultException) {
            assertTrue("Expected AuthRequired, got ${e::class.java.simpleName}", e is VaultException.AuthRequired)
        }

        // 3. Valid GCM encryption of wrong plaintext length (65 bytes instead of 64) -> Corrupt!
        val encWrongLen = provider.createEncryptCipher()
        val wrongCiphertext = encWrongLen.doFinal(ByteArray(65) { 2 })
        val wrongFramed = ByteArray(1 + KeyVault.IV_LEN + wrongCiphertext.size)
        wrongFramed[0] = KeyVault.FORMAT_VERSION
        System.arraycopy(encWrongLen.iv, 0, wrongFramed, 1, KeyVault.IV_LEN)
        System.arraycopy(wrongCiphertext, 0, wrongFramed, 1 + KeyVault.IV_LEN, wrongCiphertext.size)
        keyFile.writeBytes(wrongFramed)
        try {
            vault.loadWithCipher(vault.prepareDecryptCipher())
            fail("Expected VaultException.Corrupt on wrong plaintext length")
        } catch (_: VaultException.Corrupt) {
            // expected
        }
    }

    @Test
    fun ownerConfirmationRequiresRealDecryptionIsSingleUseAndExpiresAfter60Seconds() {
        val dir = tempFolder.newFolder("vault-confirm")
        val provider = InMemoryAesGcmCipherProvider()
        val vault = KeyVault(dir, provider)
        val clock = TestClock(elapsedMs = 100_000L)

        val masterHex = "44".repeat(32)
        vault.saveWithCipher(vault.prepareEncryptCipher(), ByteArray(32) { 4 }, masterHex)

        // Fresh confirmation from real decryption works once within 60s.
        val conf1 = vault.confirmOwner(vault.prepareDecryptCipher(), clock)
        assertEquals(masterHex, conf1.pinnedMasterKeyHex)
        assertFalse(conf1.isUsed())
        assertFalse(conf1.isExpired(100_000L))
        assertFalse(conf1.isExpired(160_000L))
        assertTrue(conf1.isExpired(160_001L))
        assertTrue(conf1.tryConsume(159_999L))
        assertTrue(conf1.isUsed())
        assertFalse("OwnerConfirmation must be single-use", conf1.tryConsume(159_999L))

        // Confirmation expired after 60s cannot be consumed.
        val conf2 = vault.confirmOwner(vault.prepareDecryptCipher(), clock)
        assertFalse(conf2.tryConsume(160_001L))
        assertFalse(conf2.isUsed())

        // Failed decryption cannot produce an OwnerConfirmation.
        val unauthCipher = FailingDoFinalCipher { throw ProviderException("no fingerprint") }
        try {
            vault.confirmOwner(unauthCipher, clock)
            fail("Expected AuthRequired when confirmation decryption fails")
        } catch (_: VaultException.AuthRequired) {
            // expected
        }
    }

    @Test
    fun keyVaultRejectsCorruptTruncatedWrongVersionAndBadTagWithoutSilentOverwrite() {
        val dir = tempFolder.newFolder("vault-corrupt")
        val provider = InMemoryAesGcmCipherProvider()
        val vault = KeyVault(dir, provider)
        val keyFile = File(dir, KeyVault.OWNER_KEY_FILE)

        // Missing file -> NotFound
        try {
            vault.prepareDecryptCipher()
            fail("Expected VaultException.NotFound")
        } catch (_: VaultException.NotFound) {
            // expected
        }

        // Valid write first
        val encCipher = vault.prepareEncryptCipher()
        vault.saveWithCipher(encCipher, ByteArray(32) { 1 }, "22".repeat(32))
        val validBytes = keyFile.readBytes()

        // 1. Flipped GCM tag byte -> Corrupt on decrypt
        val badTag = validBytes.copyOf()
        badTag[badTag.lastIndex] = (badTag[badTag.lastIndex].toInt() xor 0xFF).toByte()
        keyFile.writeBytes(badTag)
        val decBadTag = vault.prepareDecryptCipher()
        try {
            vault.loadWithCipher(decBadTag)
            fail("Expected VaultException.Corrupt on tampered GCM tag")
        } catch (_: VaultException.Corrupt) {
            // expected
        }

        // 2. Wrong format version -> Corrupt on prepareDecrypt AND refuses silent overwrite
        val badVer = validBytes.copyOf()
        badVer[0] = 0x09
        keyFile.writeBytes(badVer)
        try {
            vault.prepareDecryptCipher()
            fail("Expected VaultException.Corrupt on wrong version")
        } catch (_: VaultException.Corrupt) {
            // expected
        }
        try {
            vault.prepareEncryptCipher(allowOverwriteExisting = false)
            fail("Corrupt owner_key.bin must not be silently overwritten")
        } catch (_: VaultException.Corrupt) {
            // expected
        }

        // 3. Truncated / cut file -> Corrupt
        keyFile.writeBytes(validBytes.copyOfRange(0, 20))
        try {
            vault.prepareDecryptCipher()
            fail("Expected VaultException.Corrupt on truncated owner_key.bin")
        } catch (_: VaultException.Corrupt) {
            // expected
        }
    }

    @Test
    fun clusterStoreNeverStoresMasterKeyAndTamperingCannotChangePinnedKey() {
        val dir = tempFolder.newFolder("cluster-pin")
        val provider = InMemoryAesGcmCipherProvider()
        val vault = KeyVault(dir, provider)
        val store = ClusterStore(dir)

        val pinnedMasterHex = "12".repeat(32)
        vault.saveWithCipher(vault.prepareEncryptCipher(), ByteArray(32) { 9 }, pinnedMasterHex)

        val profile = ClusterProfile(
            name = "Home Lab",
            lanAddr = "192.0.2.10:8088",
            p2pTicket = "iroh://ticket-1",
            relayUrl = "https://relay.example.invalid",
            memberId = "0123456789abcdef",
            pairedAtEpochSec = 1_767_225_600L,
        )
        store.save(profile)

        val clusterFile = File(dir, ClusterStore.CLUSTER_FILE)
        val rawText = clusterFile.readText(Charsets.UTF_8)
        assertFalse("cluster.json must not contain master key", rawText.contains("master_key"))
        assertFalse("cluster.json must not contain master key hex", rawText.contains(pinnedMasterHex))

        // Simulate an attacker editing cluster.json to inject a spoofed master key and address.
        val tampered = JSONObject(rawText)
        tampered.put("master_key_hex", "ff".repeat(32))
        tampered.put("lan_addr", "192.0.2.99:8088")
        clusterFile.writeText(tampered.toString(2))

        val loadedProfile = store.load()
        assertNotNull(loadedProfile)
        assertEquals("192.0.2.99:8088", loadedProfile!!.lanAddr)

        // The pinned master public key still comes solely from owner_key.bin.
        val unlocked = vault.loadWithCipher(vault.prepareDecryptCipher())
        assertEquals(pinnedMasterHex, unlocked.pinnedMasterKeyHex)
        unlocked.wipe()
    }

    @Test
    fun clusterStoreRejectsBrokenOrCutFilesAndAppliesHandoverCleanly() {
        val dir = tempFolder.newFolder("cluster-corrupt")
        val store = ClusterStore(dir)
        assertNull(store.load())

        val clusterFile = File(dir, ClusterStore.CLUSTER_FILE)

        val brokenPayloads = listOf(
            "",
            """{"version":1,"name":"Home",""",
            """{"version":99,"name":"Home","lan_addr":"192.0.2.10:8088","member_id":"abcd","paired_at":1}""",
            """{"version":1,"name":"Home","member_id":"abcd","paired_at":1}""",
            """{"version":1,"name":"","lan_addr":"192.0.2.10:8088","member_id":"abcd","paired_at":1}""",
        )
        for (payload in brokenPayloads) {
            clusterFile.writeText(payload)
            try {
                store.load()
                fail("Expected ClusterStoreCorruptException for payload: $payload")
            } catch (_: ClusterStoreCorruptException) {
                // expected
            }
        }

        // Valid save + handover updates both LAN and P2P, and preserves P2P if next handover is LAN-only.
        val initial = ClusterProfile(
            name = "Studio",
            lanAddr = "192.0.2.10:8088",
            p2pTicket = "iroh://old-ticket",
            memberId = "abcd1234",
            pairedAtEpochSec = 100L,
        )
        store.save(initial)

        val afterBoth = store.applyHandover(
            HandoverUpdate(
                oldMasterAddr = "192.0.2.10:8088",
                newMasterAddr = "192.0.2.20:8088",
                epoch = 2L,
                allAddrs = listOf("192.0.2.20:8088", "192.0.2.21:8088", "iroh://new-ticket"),
            ),
        )
        assertNotNull(afterBoth)
        assertEquals("192.0.2.20:8088", afterBoth!!.lanAddr)
        assertEquals("iroh://new-ticket", afterBoth.p2pTicket)

        // Applying the exact same handover again must stay idempotent (not flip to 192.0.2.21).
        val afterRepeat = store.applyHandover(
            HandoverUpdate(
                oldMasterAddr = "192.0.2.10:8088",
                newMasterAddr = "192.0.2.20:8088",
                epoch = 2L,
                allAddrs = listOf("192.0.2.20:8088", "192.0.2.21:8088", "iroh://new-ticket"),
            ),
        )
        assertEquals("192.0.2.20:8088", afterRepeat!!.lanAddr)
        assertEquals("iroh://new-ticket", afterRepeat.p2pTicket)

        // LAN-only handover keeps existing P2P ticket.
        val afterLanOnly = store.applyHandover(
            HandoverUpdate(
                oldMasterAddr = "192.0.2.20:8088",
                newMasterAddr = "192.0.2.30:8088",
                epoch = 3L,
                allAddrs = listOf("192.0.2.30:8088"),
            ),
        )
        assertEquals("192.0.2.30:8088", afterLanOnly!!.lanAddr)
        assertEquals("iroh://new-ticket", afterLanOnly.p2pTicket)
    }

    @Test
    fun pairingCodeParserAndRemoteTextSanitizer() {
        assertEquals("123456", ControlFormatting.parseSixDigitCode("123456"))
        assertEquals("123456", ControlFormatting.parseSixDigitCode("123 456"))
        assertEquals("123456", ControlFormatting.parseSixDigitCode("  12-34 56\t\n"))
        assertNull(ControlFormatting.parseSixDigitCode(""))
        assertNull(ControlFormatting.parseSixDigitCode("12345"))
        assertNull(ControlFormatting.parseSixDigitCode("1234567"))
        assertNull(ControlFormatting.parseSixDigitCode("12345a"))
        assertNull(ControlFormatting.parseSixDigitCode("123.456"))

        assertEquals(
            "laptop linux",
            ControlFormatting.sanitizeRemoteText("\u0000\u001Blaptop\n\t\u200Blinux\r"),
        )
        val longName = "a".repeat(100)
        assertEquals(ControlFormatting.MAX_REMOTE_TEXT_CHARS, ControlFormatting.sanitizeRemoteText(longName).length)
    }
}
