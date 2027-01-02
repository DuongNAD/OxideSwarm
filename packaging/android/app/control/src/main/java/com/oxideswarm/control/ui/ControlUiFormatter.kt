package com.oxideswarm.control.ui

import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlFormatting
import com.oxideswarm.control.api.WorkerSummary
import com.oxideswarm.control.session.ControlErrorInfo
import java.security.MessageDigest
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone

/**
 * Pure-Kotlin display formatting, untrusted remote text sanitization, key fingerprinting, and
 * invite option constants for OxideSwarm Control screens (design 0130a §5–§6).
 */
object ControlUiFormatter {
    const val MAX_REMOTE_TEXT_CHARS: Int = ControlFormatting.MAX_REMOTE_TEXT_CHARS

    enum class InviteRoleOption(val wireRole: String) {
        WORKER("worker"),
        CLIENT("client"),
    }

    enum class InviteDurationOption(val seconds: Long) {
        FIFTEEN_MINUTES(15L * 60L),
        ONE_HOUR(60L * 60L),
        ONE_DAY(24L * 60L * 60L),
    }

    data class FormattedError(
        val headline: String,
        val lastConnectedText: String? = null,
        val details: String? = null,
    )

    /**
     * Strips control characters and hidden Unicode bidirectional/direction characters, collapses
     * whitespace, and caps untrusted remote strings to plain text of at most [maxChars] chars
     * (design 0130a §5).
     */
    fun sanitizeDisplayText(raw: String?, maxChars: Int = MAX_REMOTE_TEXT_CHARS): String {
        if (raw.isNullOrEmpty()) return ""
        val filtered = buildString(raw.length) {
            for (ch in raw) {
                if (!isBidiOrHiddenFormatChar(ch)) {
                    append(ch)
                }
            }
        }
        return ControlFormatting.sanitizeRemoteText(filtered, maxChars)
    }

    private fun isBidiOrHiddenFormatChar(ch: Char): Boolean =
        ch == '\u061C' ||
            ch == '\u200B' ||
            ch == '\u200E' ||
            ch == '\u200F' ||
            ch in '\u202A'..'\u202E' ||
            ch in '\u2066'..'\u2069' ||
            ch == '\uFEFF'

    /**
     * Parses a 6-digit pairing code entered or pasted by the operator (spaces and hyphens allowed,
     * any other character or wrong digit count returns `null`).
     */
    fun parseSixDigitCode(raw: String): String? = ControlFormatting.parseSixDigitCode(raw)

    /**
     * Formats a 6-digit pairing code as `"NNN NNN"` for large on-screen comparison.
     */
    fun formatSixDigitCodeForDisplay(code: String): String {
        val clean = parseSixDigitCode(code) ?: return sanitizeDisplayText(code, 16)
        return "${clean.substring(0, 3)} ${clean.substring(3, 6)}"
    }

    /**
     * Computes the exact OxideSwarm key fingerprint (`xxxx-xxxx-xxxx-xxxx`): first 16 lowercase
     * hex characters of `SHA-256(public_key_bytes)` (`crates/core/src/noise_auth.rs`).
     */
    fun fingerprintFromPublicKeyHex(publicKeyHex: String): String {
        val clean = publicKeyHex.trim()
        if (clean.length != 64) {
            return sanitizeDisplayText(clean, 19)
        }
        val bytes = ByteArray(32)
        for (i in 0 until 32) {
            val hi = Character.digit(clean[i * 2], 16)
            val lo = Character.digit(clean[i * 2 + 1], 16)
            if (hi < 0 || lo < 0) {
                return sanitizeDisplayText(clean, 19)
            }
            bytes[i] = ((hi shl 4) or lo).toByte()
        }
        val digest = MessageDigest.getInstance("SHA-256").digest(bytes)
        val hex = buildString(16) {
            for (i in 0 until 8) {
                val b = digest[i].toInt() and 0xFF
                append(HEX_CHARS[b ushr 4])
                append(HEX_CHARS[b and 0x0F])
            }
        }
        return "${hex.substring(0, 4)}-${hex.substring(4, 8)}-${hex.substring(8, 12)}-${hex.substring(12, 16)}"
    }

    fun ownerCommandForMember(memberId: String): String {
        val clean = sanitizeDisplayText(memberId, 32)
        return "oxideswarm members owner $clean"
    }

    fun formatRelativeAgeFromSeconds(timestampSec: Long?, nowWallMs: Long): String {
        if (timestampSec == null || timestampSec <= 0L) return "never"
        return formatRelativeAgeFromMillis(timestampSec * 1000L, nowWallMs)
    }

    fun formatRelativeAgeFromMillis(timestampMs: Long?, nowWallMs: Long): String {
        if (timestampMs == null || timestampMs <= 0L) return "never"
        val diffSec = ((nowWallMs - timestampMs) / 1000L).coerceAtLeast(0L)
        return when {
            diffSec < 5L -> "just now"
            diffSec < 60L -> "${diffSec}s ago"
            diffSec < 3600L -> "${diffSec / 60L}m ago"
            diffSec < 86400L -> "${diffSec / 3600L}h ago"
            else -> "${diffSec / 86400L}d ago"
        }
    }

    fun formatDateTimeSeconds(
        epochSec: Long,
        timeZone: TimeZone = TimeZone.getDefault(),
    ): String = formatDateTimeMillis(epochSec * 1000L, timeZone)

    fun formatDateTimeMillis(
        epochMs: Long,
        timeZone: TimeZone = TimeZone.getDefault(),
    ): String {
        val sdf = SimpleDateFormat("yyyy-MM-dd HH:mm", Locale.US)
        sdf.timeZone = timeZone
        return sdf.format(Date(epochMs))
    }

    fun formatTimeMillis(
        epochMs: Long,
        timeZone: TimeZone = TimeZone.getDefault(),
    ): String {
        val sdf = SimpleDateFormat("HH:mm:ss", Locale.US)
        sdf.timeZone = timeZone
        return sdf.format(Date(epochMs))
    }

    /**
     * Formats [ControlErrorInfo] per design 0130a §5 ("Texts for errors").
     *
     * Never exposes a raw internal error as the only text; formats `lastConnectedWallMs` into a
     * readable timestamp for connection/timeout errors.
     */
    fun formatError(
        error: ControlErrorInfo,
        timeZone: TimeZone = TimeZone.getDefault(),
    ): FormattedError {
        val cleanRaw = sanitizeDisplayText(error.rawMessage, 240)
        return when (error.kind) {
            ControlErrorKind.REFUSED -> FormattedError(
                headline = sanitizeDisplayText(error.userHeadline, 240).ifEmpty {
                    "The master refused this request."
                },
            )
            ControlErrorKind.AUTH_FAILED -> FormattedError(
                headline = "The master does not accept this phone any more. It may have been revoked.",
                details = cleanRaw.takeIf { it.isNotEmpty() },
            )
            ControlErrorKind.INCOMPATIBLE_VERSION -> FormattedError(
                headline = if (cleanRaw.isNotEmpty()) {
                    "Update the master or this app ($cleanRaw)"
                } else {
                    "Update the master or this app"
                },
                details = cleanRaw.takeIf { it.isNotEmpty() },
            )
            ControlErrorKind.CONNECTION_FAILED, ControlErrorKind.TIMEOUT -> {
                val lastConn = error.lastConnectedWallMs?.let { wallMs ->
                    "Last connected at ${formatTimeMillis(wallMs, timeZone)}"
                }
                FormattedError(
                    headline = "No connection",
                    lastConnectedText = lastConn,
                    details = cleanRaw.takeIf { it.isNotEmpty() },
                )
            }
            ControlErrorKind.INTERNAL -> FormattedError(
                headline = sanitizeDisplayText(error.userHeadline, 120).ifEmpty {
                    "Something went wrong in the app"
                },
                details = cleanRaw.takeIf { it.isNotEmpty() },
            )
            ControlErrorKind.INVALID_INPUT -> FormattedError(
                headline = cleanRaw.ifEmpty { "Invalid input" },
            )
            ControlErrorKind.NOT_UNLOCKED -> {
                val lockedAfterSend =
                    error.rawMessage == com.oxideswarm.control.session.ControlSession.LOCKED_AFTER_SEND_MESSAGE
                FormattedError(
                    headline = if (lockedAfterSend) {
                        cleanRaw
                    } else {
                        "Unlock to continue"
                    },
                    details = if (lockedAfterSend) null else cleanRaw.takeIf { it.isNotEmpty() },
                )
            }
        }
    }

    fun formatWorkerSystem(worker: WorkerSummary): String {
        val mobileOs = sanitizeDisplayText(worker.mobileOsVersion)
        if (mobileOs.isNotEmpty()) {
            val soc = sanitizeDisplayText(worker.mobileSocModel)
            return if (soc.isNotEmpty()) "$mobileOs ($soc)" else mobileOs
        }
        val osTag = tagValue(worker.tags, "os:")
        val archTag = tagValue(worker.tags, "arch:")
        val combined = listOfNotNull(osTag, archTag).joinToString(" / ")
        return sanitizeDisplayText(combined).ifEmpty { "Unknown system" }
    }

    fun formatWorkerCoresAndRam(worker: WorkerSummary): String {
        val ramText = if (worker.ramMb >= 1024L) {
            val gb = worker.ramMb / 1024L
            "$gb GB RAM"
        } else {
            "${worker.ramMb} MB RAM"
        }
        return "${worker.cpuCores} cores, $ramText"
    }

    fun formatWorkerGpu(worker: WorkerSummary): String {
        if (!worker.hasGpu) return "No GPU"
        if (worker.isSimulatedGpu) return "Simulated GPU"
        val name = sanitizeDisplayText(worker.gpuDeviceName).ifEmpty { "GPU" }
        val vram = worker.vramMb?.takeIf { it > 0L }?.let { " (${it} MB VRAM)" }.orEmpty()
        return "$name$vram"
    }

    fun formatWorkerLoad(worker: WorkerSummary): String {
        val parts = mutableListOf<String>()
        tagValue(worker.tags, "state:")?.let { parts.add(sanitizeDisplayText(it, 24)) }
        tagValue(worker.tags, "slots:")?.let { parts.add("slots ${sanitizeDisplayText(it, 16)}") }
        tagValue(worker.tags, "link:")?.let { parts.add(sanitizeDisplayText(it, 32)) }
        if (worker.mobileBatteryPct != null) {
            val charge = if (worker.mobileIsCharging == true) " charging" else ""
            parts.add("battery ${worker.mobileBatteryPct}%$charge")
        }
        if (worker.mobileThermalThrottled == true) {
            parts.add("thermal throttled")
        }
        return parts.joinToString(" · ").ifEmpty { "Ready" }
    }

    private fun tagValue(tags: List<String>, prefix: String): String? =
        tags.firstOrNull { it.startsWith(prefix) }
            ?.removePrefix(prefix)
            ?.trim()
            ?.takeIf { it.isNotEmpty() }

    private const val HEX_CHARS: String = "0123456789abcdef"
}
