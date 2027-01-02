package com.oxideswarm.worker

import com.oxideswarm.worker.settings.KeyValueStore
import com.oxideswarm.worker.settings.SavedWorkerSettings
import com.oxideswarm.worker.settings.WorkerSettings
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

private class InMemoryStore : KeyValueStore {
    val data = mutableMapOf<String, Any>()
    override fun contains(key: String): Boolean = data.containsKey(key)
    override fun getString(key: String): String? = data[key] as? String
    override fun getInt(key: String, defaultValue: Int): Int = (data[key] as? Int) ?: defaultValue
    override fun getLong(key: String, defaultValue: Long): Long = (data[key] as? Long) ?: defaultValue
    override fun getBoolean(key: String, defaultValue: Boolean): Boolean =
        (data[key] as? Boolean) ?: defaultValue

    override fun putString(key: String, value: String) {
        data[key] = value
    }

    override fun putInt(key: String, value: Int) {
        data[key] = value
    }

    override fun putLong(key: String, value: Long) {
        data[key] = value
    }

    override fun putBoolean(key: String, value: Boolean) {
        data[key] = value
    }

    override fun remove(key: String) {
        data.remove(key)
    }
}

class WorkerSettingsTest {

    @Test
    fun emptyStoreHasNoTargetAndNeverFallsBackToLoopbackOrPlaceholder() {
        val general = InMemoryStore()
        val secure = InMemoryStore()
        val settings = WorkerSettings(general, secure)

        val loaded = settings.load("android-test", 4, 4096L)
        assertNull(loaded.masterAddress)
        assertNull(loaded.p2pTicket)
        assertNull(loaded.clusterSecret)
        assertFalse(loaded.hasTarget())
        assertNull(loaded.toWorkerConfig())
        assertEquals("", loaded.inputFieldValue())
        assertEquals("not configured", loaded.redactedTarget())
    }

    @Test
    fun p2pTicketAndSecretGoOnlyToSecureStoreAndNoIrohP2pPlaceholder() {
        val general = InMemoryStore()
        val secure = InMemoryStore()
        val settings = WorkerSettings(general, secure)
        val ticket = """{"id":"node_abc_123","addrs":[{"type":"relay","url":"https://relay.example/"}]}"""
        val secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

        val input = WorkerSettings.fromUserInput(
            masterOrTicket = ticket,
            workerName = "pixel-test",
            defaultWorkerName = "android-default",
            cores = 6,
            ramMb = 6144L,
            simulateGpu = false,
            autoStartOnBoot = true,
            clusterSecret = secret
        )
        settings.save(input)

        // Both sensitive tokens live exclusively in secureStore, never in generalStore.
        assertEquals(ticket, secure.getString(WorkerSettings.KEY_P2P_TICKET))
        assertEquals(secret, secure.getString(WorkerSettings.KEY_CLUSTER_SECRET))
        assertFalse(general.contains(WorkerSettings.KEY_P2P_TICKET))
        assertFalse(general.contains(WorkerSettings.KEY_CLUSTER_SECRET))
        assertFalse(general.contains(WorkerSettings.KEY_MASTER))

        // Reload (as an empty START_STICKY intent or BootCompletedReceiver would).
        val loaded = settings.load("android-default", 2, 2048L)
        assertTrue(loaded.hasTarget())
        assertNull(loaded.masterAddress)
        assertEquals(ticket, loaded.p2pTicket)
        assertEquals(secret, loaded.clusterSecret)
        assertEquals("pixel-test", loaded.workerName)
        assertEquals(6, loaded.cores)
        assertEquals(6144L, loaded.ramMb)
        assertEquals("P2P ticket", loaded.redactedTarget())
        assertFalse(loaded.redactedTarget().contains("node_abc_123"))

        val cfg = loaded.toWorkerConfig()
        assertNotNull(cfg)
        assertEquals("", cfg!!.masterAddress)
        assertEquals(ticket, cfg.p2pTicket)
        assertEquals(secret, cfg.clusterSecret)
    }

    @Test
    fun tcpMasterSavesCleanlyAndClearsOldTicket() {
        val general = InMemoryStore()
        val secure = InMemoryStore()
        val settings = WorkerSettings(general, secure)
        val ticket = """{"id":"old_ticket","addrs":[]}"""
        settings.save(
            WorkerSettings.fromUserInput(
                masterOrTicket = ticket,
                workerName = "w1",
                defaultWorkerName = "d",
                cores = 4,
                ramMb = 4096L,
                simulateGpu = false,
                autoStartOnBoot = false,
                clusterSecret = null
            )
        )
        assertTrue(secure.contains(WorkerSettings.KEY_P2P_TICKET))

        settings.save(
            WorkerSettings.fromUserInput(
                masterOrTicket = "192.0.2.10:8088",
                workerName = "w1",
                defaultWorkerName = "d",
                cores = 4,
                ramMb = 4096L,
                simulateGpu = true,
                autoStartOnBoot = false,
                clusterSecret = null
            )
        )
        val loaded = settings.load("d", 1, 1024L)
        assertEquals("192.0.2.10:8088", loaded.masterAddress)
        assertNull(loaded.p2pTicket)
        assertFalse(secure.contains(WorkerSettings.KEY_P2P_TICKET))
        assertFalse(loaded.autoStartOnBoot)
        assertTrue(loaded.simulateGpu)
        assertEquals("192.0.2.10:8088", loaded.toWorkerConfig()?.masterAddress)
    }

    @Test
    fun legacyIrohPlaceholderAndLegacySecretAreCleanedUpOnLoad() {
        val general = InMemoryStore()
        val secure = InMemoryStore()
        general.putString(WorkerSettings.KEY_MASTER, "iroh-p2p")
        general.putString(WorkerSettings.KEY_CLUSTER_SECRET, "abcdef0123456789abcdef0123456789")

        val settings = WorkerSettings(general, secure)
        val loaded = settings.load("android-default", 2, 2048L)

        // Legacy "iroh-p2p" without a saved ticket must NOT be treated as a real target.
        assertNull(loaded.masterAddress)
        assertFalse(loaded.hasTarget())
        assertNull(loaded.toWorkerConfig())

        // Legacy secret migrated out of generalStore into secureStore.
        assertEquals("abcdef0123456789abcdef0123456789", loaded.clusterSecret)
        assertFalse(general.contains(WorkerSettings.KEY_CLUSTER_SECRET))
        assertEquals("abcdef0123456789abcdef0123456789", secure.getString(WorkerSettings.KEY_CLUSTER_SECRET))
    }

    @Test
    fun savedSettingsWithBlankFieldsRefusesToBuildConfig() {
        val blank = SavedWorkerSettings(
            masterAddress = "   ",
            p2pTicket = "",
            clusterSecret = null,
            workerName = "w",
            cores = 2,
            ramMb = 2048L,
            simulateGpu = false,
            autoStartOnBoot = true
        )
        assertFalse(blank.hasTarget())
        assertNull(blank.toWorkerConfig())
    }
}
