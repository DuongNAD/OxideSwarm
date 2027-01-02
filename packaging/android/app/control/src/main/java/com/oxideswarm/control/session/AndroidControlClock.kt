package com.oxideswarm.control.session

import android.os.SystemClock

/**
 * Production Android [ControlClock] using `SystemClock.elapsedRealtime()`, which keeps counting
 * while the device is in deep sleep so the 5-minute background lock timeout and 60-second
 * [com.oxideswarm.control.keys.OwnerConfirmation] window are always honored accurately
 * (design 0130a §3).
 */
class AndroidControlClock : ControlClock {
    override fun elapsedRealtimeMs(): Long = SystemClock.elapsedRealtime()
    override fun wallClockMs(): Long = System.currentTimeMillis()
}
