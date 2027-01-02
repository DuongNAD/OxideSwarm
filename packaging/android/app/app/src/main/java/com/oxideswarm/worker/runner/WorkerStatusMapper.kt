package com.oxideswarm.worker.runner

import java.util.Locale

/**
 * High-level connection states displayed in `MainActivity` and the foreground notification,
 * mapped from `OxideWorkerBridge.getWorkerStatus()` (`AND-4`, design 0128 AN2 (d)).
 */
enum class WorkerConnectionState {
    STARTING,
    CONNECTED,
    SLEEPING,
    REFUSED,
    LOST,
    STOPPED
}

data class WorkerStatusView(
    val connectionState: WorkerConnectionState,
    val workerState: WorkerState,
    val statusLabel: String,
    val detail: String,
    val notificationTitle: String,
    val notificationDetail: String,
    val reason: String?,
    val activeTasks: Int,
    val totalTasks: Int,
    val workerId: String,
    val batteryTempDisplay: String
)

/**
 * Pure-Kotlin mapper from `nativeGetWorkerStatus()` JSON to [WorkerStatusView].
 *
 * Avoids `org.json.JSONObject` so JVM unit tests run without Android framework stubs.
 */
object WorkerStatusMapper {

    fun formatTemperature(tempC: Double?): String {
        if (tempC == null || !tempC.isFinite() || tempC == -1.0 || tempC < -50.0 || tempC > 120.0) {
            return "unknown"
        }
        return String.format(Locale.US, "%.1f C", tempC)
    }

    fun parseStatusJson(json: String, targetLabel: String = "master"): WorkerStatusView {
        val rawStatus = extractString(json, "status").orEmpty()
        val connState = extractString(json, "connection_state")?.lowercase(Locale.US)
        val connected = extractBoolean(json, "connected") == true
        val reason = extractString(json, "reason")?.takeIf { it.isNotBlank() }
        val activeTasks = extractInt(json, "active_tasks") ?: 0
        val totalTasks = extractInt(json, "tasks_started") ?: 0
        val workerId = extractString(json, "worker_id").orEmpty()
        val linkKind = extractString(json, "link_kind")?.takeIf { it.isNotBlank() }
        val tempDisplayFromJson = extractString(json, "battery_temperature_display")
            ?.takeIf { it.isNotBlank() && it != "-1.0" && it != "-1.0 C" }
        val tempDisplay = tempDisplayFromJson
            ?: formatTemperature(extractDouble(json, "battery_temperature"))

        val resolvedState = when {
            connState == "connected" || connected || rawStatus == "RUNNING" ->
                WorkerConnectionState.CONNECTED
            connState == "sleeping" || rawStatus == "SLEEPING" ->
                WorkerConnectionState.SLEEPING
            connState == "refused" ||
                rawStatus.startsWith("REFUSED:") ||
                rawStatus.startsWith("ERROR:") ||
                rawStatus.startsWith("SPAWN_ERROR:") ->
                WorkerConnectionState.REFUSED
            connState == "lost" || rawStatus == "LOST" ->
                WorkerConnectionState.LOST
            connState == "starting" || rawStatus == "STARTING" ->
                WorkerConnectionState.STARTING
            connState == "stopping" || rawStatus == "STOPPING" ||
                connState == "stopped" || rawStatus == "STOPPED" || rawStatus.isEmpty() ->
                WorkerConnectionState.STOPPED
            else -> WorkerConnectionState.STOPPED
        }

        val effectiveReason = reason ?: when {
            rawStatus.startsWith("REFUSED:") -> rawStatus.removePrefix("REFUSED:").trim()
            rawStatus.startsWith("ERROR:") -> rawStatus.removePrefix("ERROR:").trim()
            rawStatus.startsWith("SPAWN_ERROR:") -> rawStatus.removePrefix("SPAWN_ERROR:").trim()
            else -> null
        }?.takeIf { it.isNotBlank() }

        return when (resolvedState) {
            WorkerConnectionState.CONNECTED -> {
                val linkSuffix = if (linkKind != null) " ($linkKind)" else ""
                val detail = "Connected$linkSuffix | Active: $activeTasks | Started: $totalTasks | Temp: $tempDisplay"
                WorkerStatusView(
                    connectionState = WorkerConnectionState.CONNECTED,
                    workerState = WorkerState.RUNNING,
                    statusLabel = "RUNNING",
                    detail = detail,
                    notificationTitle = "Connected | $targetLabel",
                    notificationDetail = "Active: $activeTasks | Started: $totalTasks | Temp: $tempDisplay",
                    reason = null,
                    activeTasks = activeTasks,
                    totalTasks = totalTasks,
                    workerId = workerId,
                    batteryTempDisplay = tempDisplay
                )
            }
            WorkerConnectionState.STARTING -> WorkerStatusView(
                connectionState = WorkerConnectionState.STARTING,
                workerState = WorkerState.STARTING,
                statusLabel = "STARTING",
                detail = "Connecting to $targetLabel...",
                notificationTitle = "Starting | $targetLabel",
                notificationDetail = "Waiting for master registration...",
                reason = null,
                activeTasks = activeTasks,
                totalTasks = totalTasks,
                workerId = workerId,
                batteryTempDisplay = tempDisplay
            )
            WorkerConnectionState.SLEEPING -> WorkerStatusView(
                connectionState = WorkerConnectionState.SLEEPING,
                workerState = WorkerState.STARTING,
                statusLabel = "SLEEPING",
                detail = "Sleeping (tasks evacuated); will reconnect on wake",
                notificationTitle = "Sleeping | $targetLabel",
                notificationDetail = "Device idle; tasks evacuated until wake",
                reason = effectiveReason ?: "system sleep",
                activeTasks = 0,
                totalTasks = totalTasks,
                workerId = workerId,
                batteryTempDisplay = tempDisplay
            )
            WorkerConnectionState.REFUSED -> {
                val msg = effectiveReason ?: "Rejected by master"
                WorkerStatusView(
                    connectionState = WorkerConnectionState.REFUSED,
                    workerState = WorkerState.ERROR,
                    statusLabel = "REFUSED",
                    detail = "Refused: $msg",
                    notificationTitle = "Refused | $targetLabel",
                    notificationDetail = msg,
                    reason = msg,
                    activeTasks = activeTasks,
                    totalTasks = totalTasks,
                    workerId = workerId,
                    batteryTempDisplay = tempDisplay
                )
            }
            WorkerConnectionState.LOST -> {
                val msg = effectiveReason ?: "Connection to master lost; reconnecting"
                WorkerStatusView(
                    connectionState = WorkerConnectionState.LOST,
                    workerState = WorkerState.ERROR,
                    statusLabel = "LOST",
                    detail = "Connection lost: $msg",
                    notificationTitle = "Lost | $targetLabel",
                    notificationDetail = msg,
                    reason = msg,
                    activeTasks = activeTasks,
                    totalTasks = totalTasks,
                    workerId = workerId,
                    batteryTempDisplay = tempDisplay
                )
            }
            WorkerConnectionState.STOPPED -> {
                val label = if (rawStatus == "STOPPING") "STOPPING" else "STOPPED"
                val detail = if (rawStatus == "STOPPING") "Stopping worker..." else "Worker stopped"
                WorkerStatusView(
                    connectionState = WorkerConnectionState.STOPPED,
                    workerState = WorkerState.STOPPED,
                    statusLabel = label,
                    detail = detail,
                    notificationTitle = "Stopped",
                    notificationDetail = detail,
                    reason = null,
                    activeTasks = 0,
                    totalTasks = totalTasks,
                    workerId = workerId,
                    batteryTempDisplay = tempDisplay
                )
            }
        }
    }

    private fun findValueStart(json: String, key: String): Int? {
        val needle = "\"$key\""
        var idx = 0
        while (idx < json.length) {
            val pos = json.indexOf(needle, idx)
            if (pos < 0) return null
            var after = pos + needle.length
            while (after < json.length && json[after].isWhitespace()) after++
            if (after < json.length && json[after] == ':') {
                after++
                while (after < json.length && json[after].isWhitespace()) after++
                return after
            }
            idx = pos + needle.length
        }
        return null
    }

    private fun extractString(json: String, key: String): String? {
        val start = findValueStart(json, key) ?: return null
        if (start >= json.length || json[start] != '"') return null
        val sb = StringBuilder()
        var i = start + 1
        while (i < json.length) {
            val ch = json[i]
            if (ch == '\\' && i + 1 < json.length) {
                when (val next = json[i + 1]) {
                    '"' -> sb.append('"')
                    '\\' -> sb.append('\\')
                    '/' -> sb.append('/')
                    'n' -> sb.append('\n')
                    'r' -> sb.append('\r')
                    't' -> sb.append('\t')
                    'u' -> {
                        if (i + 5 < json.length) {
                            val code = json.substring(i + 2, i + 6).toIntOrNull(16)
                            if (code != null) {
                                sb.append(code.toChar())
                                i += 4
                            }
                        }
                    }
                    else -> sb.append(next)
                }
                i += 2
            } else if (ch == '"') {
                return sb.toString()
            } else {
                sb.append(ch)
                i++
            }
        }
        return null
    }

    private fun extractToken(json: String, key: String): String? {
        val start = findValueStart(json, key) ?: return null
        if (start >= json.length || json[start] == '"') return null
        var end = start
        while (end < json.length && json[end] !in charArrayOf(',', '}', ']', ' ', '\t', '\r', '\n')) {
            end++
        }
        return json.substring(start, end).takeIf { it.isNotEmpty() && it != "null" }
    }

    private fun extractBoolean(json: String, key: String): Boolean? = when (extractToken(json, key)) {
        "true" -> true
        "false" -> false
        else -> null
    }

    private fun extractInt(json: String, key: String): Int? =
        extractToken(json, key)?.toIntOrNull()

    private fun extractDouble(json: String, key: String): Double? =
        extractToken(json, key)?.toDoubleOrNull()
}
