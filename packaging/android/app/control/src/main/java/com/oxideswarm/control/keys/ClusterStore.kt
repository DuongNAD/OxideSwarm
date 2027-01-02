package com.oxideswarm.control.keys

import com.oxideswarm.control.api.ClusterProfile
import com.oxideswarm.control.api.HandoverUpdate
import org.json.JSONObject
import java.io.File
import java.io.IOException

/**
 * Raised when `cluster.json` exists on disk but is unreadable, truncated, or malformed.
 * Per design 0130a §2, a broken file is never silently overwritten.
 */
class ClusterStoreCorruptException(message: String, cause: Throwable? = null) :
    Exception(message, cause)

/**
 * Persistence for mutable cluster address metadata in `noBackupFilesDir/cluster.json`
 * (design 0130a §2).
 *
 * Security invariant: `cluster.json` stores ONLY mutable routing and display metadata (cluster
 * name, LAN address, P2P ticket, relay URL, member ID, paired timestamp). The pinned master
 * public key is NEVER read from or written to `cluster.json`; it comes solely from [KeyVault].
 */
class ClusterStore(
    private val baseDir: File,
) {
    private val clusterFile: File
        get() = File(baseDir, CLUSTER_FILE)

    fun exists(): Boolean = clusterFile.exists()

    /**
     * Loads `cluster.json`, returning `null` ONLY when the file does not exist.
     * Throws [ClusterStoreCorruptException] if the file exists but cannot be parsed.
     */
    fun load(): ClusterProfile? {
        if (!clusterFile.exists()) {
            return null
        }
        if (!clusterFile.isFile) {
            throw ClusterStoreCorruptException("cluster.json is not a regular file")
        }
        val length = clusterFile.length()
        if (length == 0L || length > MAX_CLUSTER_FILE_BYTES) {
            throw ClusterStoreCorruptException("cluster.json has invalid size $length bytes")
        }
        val text = try {
            clusterFile.readText(Charsets.UTF_8)
        } catch (e: IOException) {
            throw ClusterStoreCorruptException("Could not read cluster.json", e)
        }
        return try {
            val obj = JSONObject(text)
            val version = obj.optInt("version", 1)
            if (version != FILE_VERSION) {
                throw ClusterStoreCorruptException("Unsupported cluster.json version: $version")
            }
            val name = obj.requireNonBlankString("name")
            val memberId = obj.requireNonBlankString("member_id")
            if (!obj.has("paired_at") || obj.isNull("paired_at")) {
                throw ClusterStoreCorruptException("cluster.json missing required 'paired_at'")
            }
            val pairedAt = obj.getLong("paired_at")
            val lanAddr = obj.optNonBlankString("lan_addr")
            val p2pTicket = obj.optNonBlankString("p2p_ticket")
            val relayUrl = obj.optNonBlankString("relay_url")
            if (lanAddr == null && p2pTicket == null) {
                throw ClusterStoreCorruptException("cluster.json must contain lan_addr or p2p_ticket")
            }
            ClusterProfile(
                name = name,
                lanAddr = lanAddr,
                p2pTicket = p2pTicket,
                relayUrl = relayUrl,
                memberId = memberId,
                pairedAtEpochSec = pairedAt,
            )
        } catch (e: ClusterStoreCorruptException) {
            throw e
        } catch (e: Exception) {
            throw ClusterStoreCorruptException(
                "cluster.json is malformed: ${e.message ?: e::class.java.simpleName}",
                e,
            )
        }
    }

    /**
     * Atomically writes `cluster.json` (temp file -> fsync -> rename).
     * Never writes any master public key field.
     */
    fun save(profile: ClusterProfile) {
        require(profile.name.isNotBlank()) { "cluster name must not be blank" }
        require(profile.memberId.isNotBlank()) { "memberId must not be blank" }
        require(!profile.lanAddr.isNullOrBlank() || !profile.p2pTicket.isNullOrBlank()) {
            "cluster profile must provide lanAddr or p2pTicket"
        }
        val obj = JSONObject().apply {
            put("version", FILE_VERSION)
            put("name", profile.name.trim())
            if (!profile.lanAddr.isNullOrBlank()) {
                put("lan_addr", profile.lanAddr.trim())
            }
            if (!profile.p2pTicket.isNullOrBlank()) {
                put("p2p_ticket", profile.p2pTicket.trim())
            }
            if (!profile.relayUrl.isNullOrBlank()) {
                put("relay_url", profile.relayUrl.trim())
            }
            put("member_id", profile.memberId.trim())
            put("paired_at", profile.pairedAtEpochSec)
        }
        val bytes = (obj.toString(2) + "\n").toByteArray(Charsets.UTF_8)
        KeyVault.writeAtomicSyncRename(clusterFile, bytes)
    }

    /**
     * Applies a master handover update to `cluster.json` immediately (design 0130a §4).
     *
     * Updates `lanAddr` and/or `p2pTicket` from [update], preserving the existing P2P ticket if
     * the handover notice only advertised TCP addresses. Returns the updated [ClusterProfile], or
     * `null` if no `cluster.json` exists yet.
     */
    fun applyHandover(update: HandoverUpdate): ClusterProfile? {
        val current = load() ?: return null
        val updated = computeHandover(current, update)
        if (updated != current) {
            save(updated)
        }
        return updated
    }

    fun delete() {
        if (clusterFile.exists()) {
            clusterFile.delete()
        }
    }

    private fun JSONObject.requireNonBlankString(key: String): String {
        if (!has(key) || isNull(key)) {
            throw ClusterStoreCorruptException("cluster.json missing required '$key'")
        }
        val value = getString(key).trim()
        if (value.isEmpty()) {
            throw ClusterStoreCorruptException("cluster.json field '$key' must not be blank")
        }
        return value
    }

    private fun JSONObject.optNonBlankString(key: String): String? {
        if (!has(key) || isNull(key)) return null
        return getString(key).trim().takeIf { it.isNotEmpty() }
    }

    companion object {
        const val CLUSTER_FILE: String = "cluster.json"
        const val FILE_VERSION: Int = 1
        const val MAX_CLUSTER_FILE_BYTES: Long = 64 * 1024L

        /**
         * Pure computation of the updated [ClusterProfile] for a [HandoverUpdate] without
         * touching disk, so callers can keep the new address in memory even if saving fails.
         */
        fun computeHandover(current: ClusterProfile, update: HandoverUpdate): ClusterProfile {
            val candidates = buildList {
                if (update.newMasterAddr.isNotBlank()) {
                    add(update.newMasterAddr.trim())
                }
                for (addr in update.allAddrs) {
                    val clean = addr.trim()
                    if (clean.isNotEmpty() && clean !in this) {
                        add(clean)
                    }
                }
            }
            var nextLan = current.lanAddr
            var nextTicket = current.p2pTicket
            var pickedLan = false
            var pickedTicket = false
            for (addr in candidates) {
                if (looksLikeP2pTicket(addr)) {
                    if (!pickedTicket) {
                        nextTicket = addr
                        pickedTicket = true
                    }
                } else if (!pickedLan) {
                    nextLan = addr
                    pickedLan = true
                }
            }
            return current.copy(
                lanAddr = nextLan,
                p2pTicket = nextTicket,
            )
        }

        internal fun looksLikeP2pTicket(addr: String): Boolean {
            val trimmed = addr.trim()
            return trimmed.startsWith("iroh://") ||
                trimmed.startsWith("{") ||
                (trimmed.startsWith("node1") && trimmed.length > 32 && !trimmed.contains(':') && !trimmed.contains('.'))
        }
    }
}
