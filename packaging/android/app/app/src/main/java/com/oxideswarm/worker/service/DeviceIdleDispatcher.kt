package com.oxideswarm.worker.service

/**
 * Coordinates Android `PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED` transitions (`AND-3`,
 * design 0128 AN3) before invoking the native `SystemPowerEvent` bridge.
 *
 * Pure Kotlin so JVM unit tests verify sleep/wake routing and duplicate non-idle suppression
 * without Android framework stubs.
 */
class DeviceIdleDispatcher(
    private val deliverIdleModeChanged: (Boolean) -> Boolean
) {
    private val lock = Any()
    private var lastDeliveredIdle: Boolean? = null

    fun reset() {
        synchronized(lock) {
            lastDeliveredIdle = null
        }
    }

    /**
     * Routes a device-idle state transition to the native worker bridge when the worker is active.
     *
     * - Entering idle (`isIdle = true`) is forwarded to trigger pre-sleep task evacuation
     *   (`SystemPowerEvent::WillSleep` -> `Disconnecting { reason: "system sleep" }`).
     * - Exiting idle (`isIdle = false`) is forwarded after sleep so the worker reconnects with the
     *   same `worker_id` (`SystemPowerEvent::DidWake`); duplicate `isIdle = false` broadcasts while
     *   already awake are suppressed so an active session is not interrupted needlessly.
     */
    fun dispatch(isWorkerActive: Boolean, isIdle: Boolean): Boolean {
        if (!isWorkerActive) {
            return false
        }
        val previousState: Boolean?
        val shouldDeliver = synchronized(lock) {
            val prev = lastDeliveredIdle
            previousState = prev
            if (!isIdle && (prev == null || prev == false)) {
                false
            } else if (isIdle && prev == true) {
                false
            } else {
                lastDeliveredIdle = isIdle
                true
            }
        }
        if (!shouldDeliver) {
            return false
        }
        val delivered = deliverIdleModeChanged(isIdle)
        if (!delivered) {
            synchronized(lock) {
                if (lastDeliveredIdle == isIdle) {
                    lastDeliveredIdle = previousState
                }
            }
        }
        return delivered
    }
}
