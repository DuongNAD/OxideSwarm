package com.oxideswarm.worker

import com.oxideswarm.worker.service.DeviceIdleDispatcher
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DeviceIdleDispatcherTest {

    @Test
    fun deliversSleepThenWakeAndSuppressesDuplicateBroadcasts() {
        val events = mutableListOf<Boolean>()
        val dispatcher = DeviceIdleDispatcher { isIdle ->
            events.add(isIdle)
            true
        }

        // Non-idle broadcast before any sleep is a no-op so healthy sessions are not dropped.
        assertFalse(dispatcher.dispatch(isWorkerActive = true, isIdle = false))
        assertTrue(events.isEmpty())

        // Entering device idle triggers WillSleep; duplicate idle broadcast is suppressed.
        assertTrue(dispatcher.dispatch(isWorkerActive = true, isIdle = true))
        assertFalse(dispatcher.dispatch(isWorkerActive = true, isIdle = true))
        assertEquals(listOf(true), events)

        // Exiting device idle triggers DidWake; duplicate wake broadcast is suppressed.
        assertTrue(dispatcher.dispatch(isWorkerActive = true, isIdle = false))
        assertFalse(dispatcher.dispatch(isWorkerActive = true, isIdle = false))
        assertEquals(listOf(true, false), events)
    }

    @Test
    fun ignoresTransitionsWhenWorkerInactiveAndAllowsFreshCycleAfterReset() {
        val events = mutableListOf<Boolean>()
        val dispatcher = DeviceIdleDispatcher { isIdle ->
            events.add(isIdle)
            true
        }

        assertFalse(dispatcher.dispatch(isWorkerActive = false, isIdle = true))
        assertTrue(events.isEmpty())

        assertTrue(dispatcher.dispatch(isWorkerActive = true, isIdle = true))
        dispatcher.reset()
        assertTrue(dispatcher.dispatch(isWorkerActive = true, isIdle = true))
        assertTrue(dispatcher.dispatch(isWorkerActive = true, isIdle = false))
        assertEquals(listOf(true, true, false), events)
    }

    @Test
    fun failedDeliveryDoesNotLatchStateSoRetrySucceeds() {
        var failNext = true
        val attempts = mutableListOf<Boolean>()
        var sleepConfirmedCount = 0
        val dispatcher = DeviceIdleDispatcher(
            deliverIdleModeChanged = { isIdle ->
                attempts.add(isIdle)
                if (failNext) {
                    failNext = false
                    false
                } else {
                    true
                }
            },
            onSleepConfirmed = { sleepConfirmedCount += 1 },
        )

        assertFalse(dispatcher.dispatch(isWorkerActive = true, isIdle = true))
        assertEquals(0, sleepConfirmedCount)
        assertTrue(dispatcher.dispatch(isWorkerActive = true, isIdle = true))
        assertEquals(1, sleepConfirmedCount)
        assertFalse(dispatcher.dispatch(isWorkerActive = true, isIdle = true))
        assertTrue(dispatcher.dispatch(isWorkerActive = true, isIdle = false))
        assertEquals(listOf(true, true, false), attempts)
    }
}
