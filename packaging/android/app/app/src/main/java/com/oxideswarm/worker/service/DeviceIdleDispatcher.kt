package com.oxideswarm.worker.service

/**
 * Coordinates Android `PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED` transitions (`AND-3`,
 * design 0128 AN3) before invoking the native `SystemPowerEvent` bridge.
 *
 * Pure Kotlin so JVM unit tests verify sleep/wake routing and duplicate non-idle suppression
 * without Android framework stubs.
 */
class DeviceIdleDispatcher(
    private val deliverIdleModeChanged: (Boolean) -> Boolean,
    private val onSleepConfirmed: () -> Unit = {},
    private val onWakeStarting: () -> Unit = {},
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
     * - Entering idle (`isIdle = true`) delivers `SystemPowerEvent::WillSleep` first and calls
     *   [onSleepConfirmed] ONLY after the native worker confirms sleep so wake locks are released
     *   after evacuation completes.
     * - Exiting idle (`isIdle = false`) calls [onWakeStarting] BEFORE `SystemPowerEvent::DidWake`
     *   goes out so CPU/Wi-Fi/Multicast wake locks are held before reconnection begins; duplicate
     *   `isIdle = false` broadcasts while already awake are suppressed.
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
        if (!isIdle) {
            onWakeStarting()
        }
        val delivered = deliverIdleModeChanged(isIdle)
        if (delivered) {
            if (isIdle) {
                onSleepConfirmed()
            }
        } else {
            synchronized(lock) {
                if (lastDeliveredIdle == isIdle) {
                    lastDeliveredIdle = previousState
                }
            }
        }
        return delivered
    }
}
