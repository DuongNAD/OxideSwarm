package com.oxideswarm.control.bridge

import com.oxideswarm.control.api.ApprovedMember
import com.oxideswarm.control.api.CancelTaskOutcome
import com.oxideswarm.control.api.ClusterStatus
import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.ControlCallMeta
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.CreatedInvite
import com.oxideswarm.control.api.DeviceIdentity
import com.oxideswarm.control.api.EnrollState
import com.oxideswarm.control.api.HandoverUpdate
import com.oxideswarm.control.api.InviteRevoked
import com.oxideswarm.control.api.InviteSummary
import com.oxideswarm.control.api.MemberItem
import com.oxideswarm.control.api.ParsedInvite
import com.oxideswarm.control.api.PendingEnrollment
import com.oxideswarm.control.api.RejectedEnrollment
import com.oxideswarm.control.api.RenameOutcome
import com.oxideswarm.control.api.RevokeOutcome
import com.oxideswarm.control.api.WorkerIdReleased
import com.oxideswarm.control.api.WorkerSummary
import org.json.JSONArray
import org.json.JSONObject

/**
 * Strict parser for JSON envelopes produced by `crates/control_bridge` (design 0130a §4 & §6).
 *
 * Uses only `org.json` (no extra serialization libraries). Tested directly on the JVM against all
 * golden sample files in `crates/control_bridge/tests/data/envelopes/`.
 */
object EnvelopeParser {
    fun parseIdentity(rawJson: String?): ControlResult<DeviceIdentity> =
        parseObjectEnvelope(rawJson) { obj ->
            DeviceIdentity(
                publicKeyHex = obj.requireString("public_key_hex"),
                memberId = obj.requireString("member_id"),
                fingerprint = obj.requireString("fingerprint"),
            )
        }

    fun parseResetConnection(rawJson: String?): ControlResult<Boolean> =
        parseObjectEnvelope(rawJson) { obj -> obj.getBoolean("reset") }

    fun parseUpdateTarget(rawJson: String?): ControlResult<Boolean> =
        parseObjectEnvelope(rawJson) { obj -> obj.getBoolean("updated") }

    fun parseClusterStatus(rawJson: String?): ControlResult<ClusterStatus> =
        parseObjectEnvelope(rawJson) { obj ->
            val workersArr = obj.optJSONArray("workers") ?: JSONArray()
            ClusterStatus(
                totalTasks = obj.getInt("total_tasks"),
                pendingTasks = obj.getInt("pending_tasks"),
                runningTasks = obj.getInt("running_tasks"),
                completedTasks = obj.getInt("completed_tasks"),
                failedTasks = obj.getInt("failed_tasks"),
                cancelledTasks = obj.optInt("cancelled_tasks", 0),
                activeBytes = obj.getLong("active_bytes"),
                maxActiveBytes = obj.getLong("max_active_bytes"),
                workers = parseWorkersArray(workersArr),
            )
        }

    fun parseWorkersList(rawJson: String?): ControlResult<List<WorkerSummary>> =
        parseArrayEnvelope(rawJson) { arr -> parseWorkersArray(arr) }

    fun parseCancelTask(rawJson: String?): ControlResult<CancelTaskOutcome> =
        parseObjectEnvelope(rawJson) { obj ->
            CancelTaskOutcome(
                taskId = obj.requireString("task_id"),
                cancelled = obj.getBoolean("cancelled"),
            )
        }

    fun parseCreatedInvite(rawJson: String?): ControlResult<CreatedInvite> =
        parseObjectEnvelope(rawJson) { obj ->
            CreatedInvite(
                inviteId = obj.requireString("invite_id"),
                inviteToken = obj.requireString("invite_token"),
                roles = obj.requireStringList("roles"),
                maxUses = obj.getInt("max_uses"),
                expiresAt = obj.getLong("expires_at"),
                requireApproval = obj.getBoolean("require_approval"),
                masterKeyHex = obj.requireString("master_key_hex"),
                masterFingerprint = obj.requireString("master_fingerprint"),
                p2pTicket = obj.optStringOrNull("p2p_ticket"),
            )
        }

    fun parseInvitesList(rawJson: String?): ControlResult<List<InviteSummary>> =
        parseArrayEnvelope(rawJson) { arr ->
            List(arr.length()) { i ->
                val obj = arr.getJSONObject(i)
                InviteSummary(
                    inviteId = obj.requireString("invite_id"),
                    roles = obj.requireStringList("roles"),
                    usesRemaining = obj.getInt("uses_remaining"),
                    maxUses = obj.getInt("max_uses"),
                    expiresAt = obj.getLong("expires_at"),
                    requireApproval = obj.getBoolean("require_approval"),
                    revoked = obj.getBoolean("revoked"),
                )
            }
        }

    fun parseInviteRevoked(rawJson: String?): ControlResult<InviteRevoked> =
        parseObjectEnvelope(rawJson) { obj ->
            InviteRevoked(inviteId = obj.requireString("invite_id"))
        }

    fun parsePendingEnrollments(rawJson: String?): ControlResult<List<PendingEnrollment>> =
        parseArrayEnvelope(rawJson) { arr ->
            List(arr.length()) { i ->
                val obj = arr.getJSONObject(i)
                PendingEnrollment(
                    pendingId = obj.requireString("pending_id"),
                    memberId = obj.requireString("member_id"),
                    publicKeyHex = obj.requireString("public_key_hex"),
                    fingerprint = obj.requireString("fingerprint"),
                    name = obj.requireString("name"),
                    os = obj.requireString("os"),
                    arch = obj.requireString("arch"),
                    roles = obj.requireStringList("roles"),
                    inviteId = obj.requireString("invite_id"),
                    masterFingerprint = obj.requireString("master_fingerprint"),
                    remoteAddr = obj.requireString("remote_addr"),
                    requestedAt = obj.getLong("requested_at"),
                    expiresAt = obj.getLong("expires_at"),
                )
            }
        }

    fun parseApprovedMember(rawJson: String?): ControlResult<ApprovedMember> =
        parseObjectEnvelope(rawJson) { obj ->
            ApprovedMember(
                pendingId = obj.requireString("pending_id"),
                memberId = obj.requireString("member_id"),
                name = obj.requireString("name"),
                roles = obj.requireStringList("roles"),
            )
        }

    fun parseRejectedEnrollment(rawJson: String?): ControlResult<RejectedEnrollment> =
        parseObjectEnvelope(rawJson) { obj ->
            RejectedEnrollment(pendingId = obj.requireString("pending_id"))
        }

    fun parseMembersList(rawJson: String?): ControlResult<List<MemberItem>> =
        parseArrayEnvelope(rawJson) { arr ->
            List(arr.length()) { i ->
                val obj = arr.getJSONObject(i)
                MemberItem(
                    id = obj.requireString("id"),
                    name = obj.requireString("name"),
                    publicKeyHex = obj.requireString("public_key_hex"),
                    fingerprint = obj.requireString("fingerprint"),
                    roles = obj.requireStringList("roles"),
                    enrolledAt = obj.optLongOrNull("enrolled_at"),
                    lastSeen = obj.optLongOrNull("last_seen"),
                    viaInvite = obj.optStringOrNull("via_invite"),
                )
            }
        }

    fun parseRevokeOutcome(rawJson: String?): ControlResult<RevokeOutcome> =
        parseObjectEnvelope(rawJson) { obj ->
            RevokeOutcome(
                memberId = obj.requireString("member_id"),
                disconnectedSessions = obj.getInt("disconnected_sessions"),
            )
        }

    fun parseRenameOutcome(rawJson: String?): ControlResult<RenameOutcome> =
        parseObjectEnvelope(rawJson) { obj ->
            RenameOutcome(
                memberId = obj.requireString("member_id"),
                name = obj.requireString("name"),
            )
        }

    fun parseWorkerIdReleased(rawJson: String?): ControlResult<WorkerIdReleased> =
        parseObjectEnvelope(rawJson) { obj ->
            WorkerIdReleased(workerId = obj.requireString("worker_id"))
        }

    fun parseParsedInvite(rawJson: String?): ControlResult<ParsedInvite> =
        parseObjectEnvelope(rawJson) { obj ->
            ParsedInvite(
                master = obj.optStringOrNull("master"),
                hasTicket = obj.optBoolean("has_ticket", false),
                masterKeyHex = obj.requireString("master_key_hex"),
                masterFingerprint = obj.requireString("master_fingerprint"),
                inviteId = obj.requireString("invite_id"),
                expiresAt = obj.getLong("expires_at"),
                expired = obj.getBoolean("expired"),
                roles = obj.requireStringList("roles"),
                requireApproval = obj.getBoolean("require_approval"),
            )
        }

    fun parseEnrollState(rawJson: String?): ControlResult<EnrollState> =
        parseObjectEnvelope(rawJson) { obj ->
            when (val state = obj.requireString("state")) {
                "idle" -> EnrollState.Idle
                "connecting" -> EnrollState.Connecting
                "cancelled" -> EnrollState.Cancelled
                "pending" -> EnrollState.Pending(
                    pendingId = obj.requireString("pending_id"),
                    pairingCode = obj.requireString("pairing_code"),
                    masterFingerprint = obj.requireString("master_fingerprint"),
                    via = ConnectionVia.fromWire(obj.requireString("via")),
                    connectedAddr = obj.requireString("connected_addr"),
                )
                "enrolled" -> EnrollState.Enrolled(
                    memberId = obj.requireString("member_id"),
                    roles = obj.requireStringList("roles"),
                    masterKeyHex = obj.requireString("master_key_hex"),
                    masterFingerprint = obj.requireString("master_fingerprint"),
                    lanAddr = obj.optStringOrNull("lan_addr"),
                    p2pTicket = obj.optStringOrNull("p2p_ticket"),
                    via = ConnectionVia.fromWire(obj.requireString("via")),
                )
                "failed" -> EnrollState.Failed(
                    errorKind = ControlErrorKind.fromWire(obj.requireString("error_kind")),
                    message = obj.requireString("message"),
                )
                else -> throw IllegalArgumentException("unknown enroll state: $state")
            }
        }

    private fun parseWorkersArray(arr: JSONArray): List<WorkerSummary> =
        List(arr.length()) { i ->
            val obj = arr.getJSONObject(i)
            WorkerSummary(
                name = obj.requireString("name"),
                cpuCores = obj.getInt("cpu_cores"),
                ramMb = obj.getLong("ram_mb"),
                hasGpu = obj.getBoolean("has_gpu"),
                isSimulatedGpu = obj.optBoolean("is_simulated_gpu", false),
                gpuDeviceName = obj.optStringOrNull("gpu_device_name"),
                vramMb = obj.optLongOrNull("vram_mb"),
                hasCuda = obj.optBoolean("has_cuda", false),
                hasBlender = obj.optBoolean("has_blender", false),
                blenderVersion = obj.optStringOrNull("blender_version"),
                tags = obj.optStringList("tags"),
                mobileOsVersion = obj.optStringOrNull("mobile_os_version"),
                mobileSocModel = obj.optStringOrNull("mobile_soc_model"),
                mobileBatteryPct = obj.optIntOrNull("mobile_battery_pct"),
                mobileIsCharging = obj.optBooleanOrNull("mobile_is_charging"),
                mobileThermalThrottled = obj.optBooleanOrNull("mobile_thermal_throttled"),
            )
        }

    private fun <T> parseObjectEnvelope(
        rawJson: String?,
        parser: (JSONObject) -> T,
    ): ControlResult<T> = parseRootEnvelope(rawJson) { root ->
        val data = root.optJSONObject("data")
            ?: throw IllegalArgumentException("missing object 'data' in ok envelope")
        parser(data)
    }

    private fun <T> parseArrayEnvelope(
        rawJson: String?,
        parser: (JSONArray) -> T,
    ): ControlResult<T> = parseRootEnvelope(rawJson) { root ->
        val data = root.optJSONArray("data")
            ?: throw IllegalArgumentException("missing array 'data' in ok envelope")
        parser(data)
    }

    private fun <T> parseRootEnvelope(
        rawJson: String?,
        parseData: (JSONObject) -> T,
    ): ControlResult<T> {
        if (rawJson.isNullOrBlank()) {
            return ControlResult.Err(
                kind = ControlErrorKind.INTERNAL,
                message = "native control bridge returned an empty response",
            )
        }
        return try {
            val root = JSONObject(rawJson)
            if (!root.has("ok") || root.isNull("ok")) {
                return ControlResult.Err(
                    kind = ControlErrorKind.INTERNAL,
                    message = "native control bridge response missing 'ok' field",
                )
            }
            if (root.getBoolean("ok")) {
                val meta = root.optJSONObject("meta")?.let(::parseMeta)
                ControlResult.Ok(parseData(root), meta)
            } else {
                val kindRaw = root.optStringOrNull("error_kind") ?: "internal"
                val message = root.optStringOrNull("message") ?: "unknown control error"
                val handover = root.optJSONObject("handover")?.let(::parseHandover)
                ControlResult.Err(
                    kind = ControlErrorKind.fromWire(kindRaw),
                    message = message,
                    handover = handover,
                )
            }
        } catch (e: Exception) {
            ControlResult.Err(
                kind = ControlErrorKind.INTERNAL,
                message = "failed to parse control bridge response: ${e.message ?: e::class.java.simpleName}",
            )
        }
    }

    private fun parseMeta(obj: JSONObject): ControlCallMeta =
        ControlCallMeta(
            via = ConnectionVia.fromWire(obj.requireString("via")),
            connectedAddr = obj.requireString("connected_addr"),
            handover = obj.optJSONObject("handover")?.let(::parseHandover),
        )

    private fun parseHandover(obj: JSONObject): HandoverUpdate =
        HandoverUpdate(
            oldMasterAddr = obj.requireString("old_master_addr"),
            newMasterAddr = obj.requireString("new_master_addr"),
            epoch = obj.getLong("epoch"),
            allAddrs = obj.requireStringList("all_addrs"),
        )

    private fun JSONObject.requireString(key: String): String {
        if (!has(key) || isNull(key)) {
            throw IllegalArgumentException("missing required string field '$key'")
        }
        return getString(key)
    }

    private fun JSONObject.optStringOrNull(key: String): String? =
        if (!has(key) || isNull(key)) null else getString(key)

    private fun JSONObject.optLongOrNull(key: String): Long? =
        if (!has(key) || isNull(key)) null else getLong(key)

    private fun JSONObject.optIntOrNull(key: String): Int? =
        if (!has(key) || isNull(key)) null else getInt(key)

    private fun JSONObject.optBooleanOrNull(key: String): Boolean? =
        if (!has(key) || isNull(key)) null else getBoolean(key)

    private fun JSONObject.requireStringList(key: String): List<String> {
        val arr = optJSONArray(key)
            ?: throw IllegalArgumentException("missing required array field '$key'")
        return List(arr.length()) { idx -> arr.getString(idx) }
    }

    private fun JSONObject.optStringList(key: String): List<String> {
        val arr = optJSONArray(key) ?: return emptyList()
        return List(arr.length()) { idx -> arr.getString(idx) }
    }
}
