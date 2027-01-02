package com.oxideswarm.control.api

/**
 * Structured error kind returned by `oxidecontrol` JSON envelopes (`crates/control_bridge`).
 */
enum class ControlErrorKind(val wireName: String) {
    AUTH_FAILED("auth_failed"),
    CONNECTION_FAILED("connection_failed"),
    INCOMPATIBLE_VERSION("incompatible_version"),
    INTERNAL("internal"),
    INVALID_INPUT("invalid_input"),
    NOT_UNLOCKED("not_unlocked"),
    REFUSED("refused"),
    TIMEOUT("timeout");

    companion object {
        fun fromWire(raw: String): ControlErrorKind =
            values().firstOrNull { it.wireName == raw } ?: INTERNAL
    }
}

/**
 * Transport route used to satisfy a control request.
 */
enum class ConnectionVia(val wireName: String) {
    LAN("lan"),
    P2P("p2p");

    companion object {
        fun fromWire(raw: String): ConnectionVia =
            when (raw.lowercase()) {
                "p2p" -> P2P
                else -> LAN
            }
    }
}

/**
 * Master handover notice returned inside either a successful response's `meta.handover`
 * or an error envelope's `handover` field (design 0130 / 0130a).
 *
 * Callers must persist the updated addresses to `cluster.json` immediately even on error.
 */
data class HandoverUpdate(
    val oldMasterAddr: String,
    val newMasterAddr: String,
    val epoch: Long,
    val allAddrs: List<String>,
)

/**
 * Connection metadata returned on successful RPC calls (`meta` field in JSON envelopes).
 */
data class ControlCallMeta(
    val via: ConnectionVia,
    val connectedAddr: String,
    val handover: HandoverUpdate? = null,
)

/**
 * Result of any `ControlApi` call parsed from the native JSON envelope.
 */
sealed class ControlResult<out T> {
    data class Ok<out T>(
        val data: T,
        val meta: ControlCallMeta? = null,
    ) : ControlResult<T>()

    data class Err(
        val kind: ControlErrorKind,
        val message: String,
        val handover: HandoverUpdate? = null,
    ) : ControlResult<Nothing>()

    val handoverUpdate: HandoverUpdate?
        get() = when (this) {
            is Ok -> meta?.handover
            is Err -> handover
        }
}
