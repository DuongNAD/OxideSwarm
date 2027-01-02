package com.oxideswarm.worker.settings

import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import com.oxideswarm.worker.runner.WorkerConfig

/**
 * Minimal key-value storage abstraction so [WorkerSettings] can run identically on Android
 * `SharedPreferences` and in pure JVM unit tests.
 */
interface KeyValueStore {
    fun contains(key: String): Boolean
    fun getString(key: String): String?
    fun getInt(key: String, defaultValue: Int): Int
    fun getLong(key: String, defaultValue: Long): Long
    fun getBoolean(key: String, defaultValue: Boolean): Boolean

    fun putString(key: String, value: String)
    fun putInt(key: String, value: Int)
    fun putLong(key: String, value: Long)
    fun putBoolean(key: String, value: Boolean)
    fun remove(key: String)
}

private class SharedPreferencesKeyValueStore(
    private val prefs: SharedPreferences
) : KeyValueStore {
    override fun contains(key: String): Boolean = prefs.contains(key)
    override fun getString(key: String): String? = prefs.getString(key, null)
    override fun getInt(key: String, defaultValue: Int): Int = prefs.getInt(key, defaultValue)
    override fun getLong(key: String, defaultValue: Long): Long = prefs.getLong(key, defaultValue)
    override fun getBoolean(key: String, defaultValue: Boolean): Boolean =
        prefs.getBoolean(key, defaultValue)

    override fun putString(key: String, value: String) {
        prefs.edit().putString(key, value).apply()
    }

    override fun putInt(key: String, value: Int) {
        prefs.edit().putInt(key, value).apply()
    }

    override fun putLong(key: String, value: Long) {
        prefs.edit().putLong(key, value).apply()
    }

    override fun putBoolean(key: String, value: Boolean) {
        prefs.edit().putBoolean(key, value).apply()
    }

    override fun remove(key: String) {
        prefs.edit().remove(key).apply()
    }
}

/**
 * Complete persisted worker configuration shared by `MainActivity`, `OxideWorkerService`,
 * and `BootCompletedReceiver` (`AND-2`, design 0128 AN2 (a)).
 */
data class SavedWorkerSettings(
    val masterAddress: String?,
    val p2pTicket: String?,
    val clusterSecret: String?,
    val workerName: String,
    val cores: Int,
    val ramMb: Long,
    val simulateGpu: Boolean,
    val autoStartOnBoot: Boolean
) {
    /** True when either a master TCP address or a P2P ticket has been configured. */
    fun hasTarget(): Boolean =
        !p2pTicket.isNullOrBlank() || !masterAddress.isNullOrBlank()

    /** Value to pre-fill the UI master/ticket input field without injecting synthetic placeholders. */
    fun inputFieldValue(): String = p2pTicket ?: masterAddress.orEmpty()

    /** Safe single-line label for logs and notifications (never reveals the raw P2P ticket). */
    fun redactedTarget(): String = when {
        !p2pTicket.isNullOrBlank() -> "P2P ticket"
        !masterAddress.isNullOrBlank() -> masterAddress
        else -> "not configured"
    }

    /**
     * Converts saved settings to a [WorkerConfig], or returns `null` when nothing is configured.
     * Never falls back to `127.0.0.1:8088` or synthetic `iroh-p2p` hostnames.
     */
    fun toWorkerConfig(): WorkerConfig? {
        if (!hasTarget()) return null
        return WorkerConfig(
            masterAddress = masterAddress?.trim().orEmpty(),
            p2pTicket = p2pTicket?.trim()?.takeIf { it.isNotEmpty() },
            workerName = workerName,
            cores = cores,
            ramMb = ramMb,
            simulateGpu = simulateGpu,
            clusterSecret = clusterSecret?.trim()?.takeIf { it.isNotEmpty() }
        )
    }
}

/**
 * Single source of truth for loading and saving worker settings across the Activity, foreground
 * Service (including empty `START_STICKY` restarts), and BootCompletedReceiver.
 *
 * Sensitive values (`clusterSecret` and `p2pTicket`) are stored exclusively in [SECRET_PREFS_NAME]
 * (`worker_secure_tokens`), which `backup_rules.xml` and `data_extraction_rules.xml` exclude from
 * cloud backups and device transfers.
 */
class WorkerSettings(
    private val generalStore: KeyValueStore,
    private val secureStore: KeyValueStore
) {
    fun save(settings: SavedWorkerSettings) {
        val cleanTicket = settings.p2pTicket?.trim()?.takeIf { it.isNotEmpty() }
        val cleanMaster = settings.masterAddress
            ?.trim()
            ?.takeIf { it.isNotEmpty() && !it.equals(LEGACY_P2P_PLACEHOLDER, ignoreCase = true) }
        val cleanSecret = settings.clusterSecret?.trim()?.takeIf { it.isNotEmpty() }

        if (cleanTicket != null) {
            secureStore.putString(KEY_P2P_TICKET, cleanTicket)
            // Keep any optional LAN fallback only if explicitly distinct; never store "iroh-p2p".
            if (cleanMaster != null) {
                generalStore.putString(KEY_MASTER, cleanMaster)
            } else {
                generalStore.remove(KEY_MASTER)
            }
        } else {
            secureStore.remove(KEY_P2P_TICKET)
            if (cleanMaster != null) {
                generalStore.putString(KEY_MASTER, cleanMaster)
            } else {
                generalStore.remove(KEY_MASTER)
            }
        }

        if (cleanSecret != null) {
            secureStore.putString(KEY_CLUSTER_SECRET, cleanSecret)
        } else {
            secureStore.remove(KEY_CLUSTER_SECRET)
        }

        // Remove any legacy sensitive keys from the non-secure store.
        generalStore.remove(KEY_CLUSTER_SECRET)
        generalStore.remove(KEY_P2P_TICKET)

        generalStore.putString(KEY_WORKER_NAME, settings.workerName)
        generalStore.putInt(KEY_CORES, settings.cores)
        generalStore.putLong(KEY_RAM_MB, settings.ramMb)
        generalStore.putBoolean(KEY_SIMULATE_GPU, settings.simulateGpu)
        generalStore.putBoolean(KEY_AUTO_START, settings.autoStartOnBoot)
    }

    fun load(
        defaultWorkerName: String,
        defaultCores: Int,
        defaultRamMb: Long
    ): SavedWorkerSettings {
        migrateLegacySensitiveKey(KEY_CLUSTER_SECRET)
        migrateLegacySensitiveKey(KEY_P2P_TICKET)

        val storedTicket = secureStore.getString(KEY_P2P_TICKET)?.trim()?.takeIf { it.isNotEmpty() }
        val rawMaster = generalStore.getString(KEY_MASTER)?.trim()
        val storedMaster = when {
            rawMaster.isNullOrEmpty() -> null
            rawMaster.equals(LEGACY_P2P_PLACEHOLDER, ignoreCase = true) -> null
            isP2pTicketInput(rawMaster) -> {
                // Migrate any legacy ticket accidentally saved in KEY_MASTER into secureStore.
                if (storedTicket == null) {
                    secureStore.putString(KEY_P2P_TICKET, rawMaster)
                }
                generalStore.remove(KEY_MASTER)
                null
            }
            else -> rawMaster
        }
        val finalTicket = storedTicket
            ?: secureStore.getString(KEY_P2P_TICKET)?.trim()?.takeIf { it.isNotEmpty() }
        val storedSecret =
            secureStore.getString(KEY_CLUSTER_SECRET)?.trim()?.takeIf { it.isNotEmpty() }

        val name = generalStore.getString(KEY_WORKER_NAME)?.trim()?.takeIf { it.isNotEmpty() }
            ?: defaultWorkerName
        val cores = generalStore.getInt(KEY_CORES, defaultCores).coerceAtLeast(1)
        val ramMb = generalStore.getLong(KEY_RAM_MB, defaultRamMb).coerceAtLeast(256L)
        val simulateGpu = generalStore.getBoolean(KEY_SIMULATE_GPU, false)
        val autoStart = generalStore.getBoolean(KEY_AUTO_START, true)

        return SavedWorkerSettings(
            masterAddress = storedMaster,
            p2pTicket = finalTicket,
            clusterSecret = storedSecret,
            workerName = name,
            cores = cores,
            ramMb = ramMb,
            simulateGpu = simulateGpu,
            autoStartOnBoot = autoStart
        )
    }

    fun loadClusterSecret(): String? {
        migrateLegacySensitiveKey(KEY_CLUSTER_SECRET)
        return secureStore.getString(KEY_CLUSTER_SECRET)?.trim()?.takeIf { it.isNotEmpty() }
    }

    fun saveClusterSecret(secret: String?) {
        val clean = secret?.trim()?.takeIf { it.isNotEmpty() }
        if (clean == null) {
            secureStore.remove(KEY_CLUSTER_SECRET)
        } else {
            secureStore.putString(KEY_CLUSTER_SECRET, clean)
        }
        generalStore.remove(KEY_CLUSTER_SECRET)
    }

    private fun migrateLegacySensitiveKey(key: String) {
        val legacy = generalStore.getString(key)
        if (legacy != null) {
            if (!secureStore.contains(key) && legacy.isNotBlank()) {
                secureStore.putString(key, legacy.trim())
            }
            generalStore.remove(key)
        }
    }

    companion object {
        const val PREFS_NAME = "oxide_worker_prefs"
        const val SECRET_PREFS_NAME = "worker_secure_tokens"

        const val KEY_AUTO_START = "key_auto_start_boot"
        const val KEY_MASTER = "key_master_address"
        const val KEY_P2P_TICKET = "key_p2p_ticket"
        const val KEY_WORKER_NAME = "key_worker_name"
        const val KEY_CORES = "key_cpu_cores"
        const val KEY_RAM_MB = "key_ram_mb"
        const val KEY_SIMULATE_GPU = "key_simulate_gpu"
        const val KEY_CLUSTER_SECRET = "key_cluster_secret"

        const val LEGACY_P2P_PLACEHOLDER = "iroh-p2p"

        fun isP2pTicketInput(raw: String): Boolean {
            val trimmed = raw.trim()
            return trimmed.startsWith("{") && (trimmed.contains("\"id\"") || trimmed.contains("relay"))
        }

        fun fromUserInput(
            masterOrTicket: String,
            workerName: String,
            defaultWorkerName: String,
            cores: Int,
            ramMb: Long,
            simulateGpu: Boolean,
            autoStartOnBoot: Boolean,
            clusterSecret: String?
        ): SavedWorkerSettings {
            val trimmedInput = masterOrTicket.trim()
            val isTicket = isP2pTicketInput(trimmedInput)
            val ticket = if (isTicket) trimmedInput else null
            val master = if (isTicket || trimmedInput.isEmpty() ||
                trimmedInput.equals(LEGACY_P2P_PLACEHOLDER, ignoreCase = true)
            ) {
                null
            } else {
                trimmedInput
            }
            val cleanName = workerName.trim().ifEmpty { defaultWorkerName }
            return SavedWorkerSettings(
                masterAddress = master,
                p2pTicket = ticket,
                clusterSecret = clusterSecret?.trim()?.takeIf { it.isNotEmpty() },
                workerName = cleanName,
                cores = cores.coerceAtLeast(1),
                ramMb = ramMb.coerceAtLeast(256L),
                simulateGpu = simulateGpu,
                autoStartOnBoot = autoStartOnBoot
            )
        }

        fun deviceProtectedContext(context: Context): Context {
            return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                val dp = context.createDeviceProtectedStorageContext()
                try {
                    dp.moveSharedPreferencesFrom(context, PREFS_NAME)
                    dp.moveSharedPreferencesFrom(context, SECRET_PREFS_NAME)
                } catch (_: Exception) {
                    // Direct Boot before user unlock cannot access CE storage; DP already holds settings.
                }
                dp
            } else {
                context
            }
        }

        fun fromContext(context: Context): WorkerSettings {
            val storage = deviceProtectedContext(context)
            return WorkerSettings(
                generalStore = SharedPreferencesKeyValueStore(
                    storage.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                ),
                secureStore = SharedPreferencesKeyValueStore(
                    storage.getSharedPreferences(SECRET_PREFS_NAME, Context.MODE_PRIVATE)
                )
            )
        }
    }
}
