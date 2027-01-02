package com.oxideswarm.worker

import com.oxideswarm.worker.runner.WorkerState
import com.oxideswarm.worker.runner.WorkerStatusMapper
import com.oxideswarm.worker.service.WorkerServiceLifecycle
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Pure-JVM unit tests for [WorkerServiceLifecycle] covering:
 * 1. Worker self-exit recovery (re-enables Start, releases wake locks, leaves foreground, shows reason).
 * 2. Notification Stop while Activity is bound, followed by Start (re-enters foreground & locks, uses stopSelf(startId)).
 * 3. Failed start cleanup (releases wake locks and leaves foreground; stop always cleans up).
 */
class WorkerServiceLifecycleTest {

    @Test
    fun selfExitClearsActiveFlagReleasesLocksLeavesForegroundAndAllowsRestart() {
        val lc = WorkerServiceLifecycle()
        lc.onServiceCreated()

        val start1 = lc.onActionStart(startId = 1, hasConfig = true, targetLabel = "192.0.2.10:8088")
        assertTrue(start1.ensureForeground)
        assertTrue(start1.ensureWakeLocks)
        assertTrue(start1.startEngine)
        assertTrue(lc.engineActive)

        val okStart = lc.onEngineStartResult(started = true)
        assertFalse(okStart.releaseWakeLocks)
        assertFalse(okStart.leaveForeground)
        assertNull(okStart.stopSelfStartId)

        // Native worker thread exits on its own with an error.
        val selfExitView = WorkerStatusMapper.parseStatusJson(
            """{"status":"ERROR: sandbox directory is not writable","connection_state":"refused","connected":false,"reason":"sandbox directory is not writable","active_tasks":0,"tasks_started":0}""",
            "192.0.2.10:8088",
        )
        val exitEffect = lc.onBridgePoll(nativeRunning = false, statusView = selfExitView)
        assertFalse("engineActive must clear on self-exit so Start works again", lc.engineActive)
        assertFalse(lc.inForeground)
        assertFalse(lc.wakeLocksHeld)
        assertTrue(exitEffect.releaseWakeLocks)
        assertTrue(exitEffect.leaveForeground)
        assertEquals(1, exitEffect.stopSelfStartId!!)
        assertEquals(WorkerState.ERROR, exitEffect.reportedState)
        assertTrue(exitEffect.reportedMessage!!.contains("sandbox directory is not writable"))

        // Tapping Start again MUST now start the engine and re-enter foreground + locks.
        val start2 = lc.onActionStart(startId = 2, hasConfig = true, targetLabel = "192.0.2.10:8088")
        assertTrue(start2.ensureForeground)
        assertTrue(start2.ensureWakeLocks)
        assertTrue("Second Start after self-exit must launch engine", start2.startEngine)
        assertTrue(lc.engineActive)
        assertTrue(lc.inForeground)
        assertTrue(lc.wakeLocksHeld)
    }

    @Test
    fun notificationStopWhileBoundThenStartReentersForegroundAndReacquiresLocks() {
        val lc = WorkerServiceLifecycle()
        lc.onServiceCreated()

        val start1 = lc.onActionStart(startId = 10, hasConfig = true, targetLabel = "192.0.2.10:8088")
        assertTrue(start1.startEngine)
        lc.onEngineStartResult(started = true)

        // User taps Stop in the notification while MainActivity is still bound (service stays alive).
        val stopEffect = lc.onStopRequested(stopStartId = 11)
        assertTrue(stopEffect.stopEngine)
        assertTrue(stopEffect.releaseWakeLocks)
        assertTrue(stopEffect.leaveForeground)
        assertEquals(11, stopEffect.stopSelfStartId!!)
        assertFalse(lc.engineActive)
        assertFalse(lc.inForeground)
        assertFalse(lc.wakeLocksHeld)

        // User taps Start in the still-open app -> startForegroundService delivers ACTION_START to
        // the existing service instance (onCreate does NOT run again).
        val restart = lc.onActionStart(startId = 12, hasConfig = true, targetLabel = "192.0.2.10:8088")
        assertTrue("ACTION_START must call startForeground again", restart.ensureForeground)
        assertTrue("ACTION_START must re-acquire wake locks", restart.ensureWakeLocks)
        assertTrue(restart.startEngine)
        assertTrue(lc.inForeground)
        assertTrue(lc.wakeLocksHeld)
        assertTrue(lc.engineActive)
        assertEquals(12, lc.latestStartId!!)
    }

    @Test
    fun failedStartReleasesWakeLocksLeavesForegroundAndStopAlwaysCleansUp() {
        val lc = WorkerServiceLifecycle()
        lc.onServiceCreated()

        val start1 = lc.onActionStart(startId = 5, hasConfig = true, targetLabel = "192.0.2.10:8088")
        assertTrue(start1.ensureForeground)
        assertTrue(start1.ensureWakeLocks)
        assertTrue(start1.startEngine)

        // Native engine refuses to start synchronously.
        val failEffect = lc.onEngineStartResult(
            started = false,
            failureReason = "Refused: invalid cluster secret",
        )
        assertFalse(lc.engineActive)
        assertFalse(lc.inForeground)
        assertFalse(lc.wakeLocksHeld)
        assertTrue(failEffect.releaseWakeLocks)
        assertTrue(failEffect.leaveForeground)
        assertEquals(5, failEffect.stopSelfStartId!!)
        assertEquals(WorkerState.ERROR, failEffect.reportedState)
        assertEquals("Refused: invalid cluster secret", failEffect.reportedMessage)

        // Calling stopWorkerService even when engineActive is already false must still clean up.
        val redundantStop = lc.onStopRequested()
        assertFalse(redundantStop.stopEngine)
        assertTrue(redundantStop.releaseWakeLocks)
        assertTrue(redundantStop.leaveForeground)
        assertEquals(5, redundantStop.stopSelfStartId!!)

        // Unconfigured ACTION_START also cleans up immediately (still calls startForeground first
        // to satisfy startForegroundService contract before stopping).
        val noCfg = lc.onActionStart(startId = 6, hasConfig = false, targetLabel = "not configured")
        assertTrue(noCfg.ensureForeground)
        assertFalse(noCfg.startEngine)
        assertTrue(noCfg.releaseWakeLocks)
        assertTrue(noCfg.leaveForeground)
        assertEquals(6, noCfg.stopSelfStartId!!)
        assertEquals(WorkerState.ERROR, noCfg.reportedState)
    }

    @Test
    fun periodicCpuWakeLockRenewalRefreshesWhileActiveAndStopsAfterStopOrSelfExit() {
        assertTrue(
            "Renewal interval must be strictly shorter than the 24 h wake-lock timeout",
            WorkerServiceLifecycle.CPU_WAKE_LOCK_RENEW_INTERVAL_MS in 1L until WorkerServiceLifecycle.CPU_WAKE_LOCK_TIMEOUT_MS,
        )

        val lc = WorkerServiceLifecycle()
        lc.onServiceCreated()
        assertFalse(
            "Idle service before ACTION_START must not renew wake lock",
            lc.onWakeLockRenewalTick().renewCpuWakeLock,
        )

        lc.onActionStart(startId = 20, hasConfig = true, targetLabel = "192.0.2.10:8088")
        lc.onEngineStartResult(started = true)
        assertTrue(
            "Active worker must renew CPU wake lock before its 24 h timeout",
            lc.onWakeLockRenewalTick().renewCpuWakeLock,
        )

        // During reversible device-idle sleep, nativeRunning stays true, notification shows Sleeping,
        // and once sleep is confirmed wake-lock renewal pauses until wake starts.
        val sleepingView = WorkerStatusMapper.parseStatusJson(
            """{"status":"SLEEPING","connection_state":"sleeping","connected":false,"reason":"system sleep","active_tasks":0,"tasks_started":2,"worker_id":"w-1"}""",
            "192.0.2.10:8088",
        )
        val sleepPoll = lc.onBridgePoll(nativeRunning = true, statusView = sleepingView)
        assertTrue(lc.engineActive)
        assertFalse(sleepPoll.releaseWakeLocks)
        assertEquals("Sleeping | 192.0.2.10:8088", sleepPoll.notificationTitle)
        lc.onDeviceIdleSleepConfirmed()
        assertFalse(lc.onWakeLockRenewalTick().renewCpuWakeLock)
        lc.onDeviceIdleWakeStarting()
        assertTrue(lc.onWakeLockRenewalTick().renewCpuWakeLock)

        // Explicit stop disables wake-lock renewal immediately.
        lc.onStopRequested(stopStartId = 20)
        assertFalse(lc.onWakeLockRenewalTick().renewCpuWakeLock)

        // Restart, then native self-exit also disables wake-lock renewal.
        lc.onActionStart(startId = 21, hasConfig = true, targetLabel = "192.0.2.10:8088")
        lc.onEngineStartResult(started = true)
        assertTrue(lc.onWakeLockRenewalTick().renewCpuWakeLock)
        val exitView = WorkerStatusMapper.parseStatusJson(
            """{"status":"STOPPED","connection_state":"stopped","connected":false}""",
            "192.0.2.10:8088",
        )
        lc.onBridgePoll(nativeRunning = false, statusView = exitView)
        assertFalse(lc.onWakeLockRenewalTick().renewCpuWakeLock)

        // Failed start also disables wake-lock renewal.
        lc.onActionStart(startId = 22, hasConfig = true, targetLabel = "192.0.2.10:8088")
        lc.onEngineStartResult(started = false, failureReason = "Refused")
        assertFalse(lc.onWakeLockRenewalTick().renewCpuWakeLock)
    }

    @Test
    fun sleepReleasesLocksAfterConfirmWakeReacquiresBeforeDidWakeAndStopsRenewalDuringSleep() {
        val lc = WorkerServiceLifecycle()
        lc.onServiceCreated()
        lc.onActionStart(startId = 30, hasConfig = true, targetLabel = "192.0.2.10:8088")
        lc.onEngineStartResult(started = true)

        val trace = mutableListOf<String>()
        val dispatcher = com.oxideswarm.worker.service.DeviceIdleDispatcher(
            deliverIdleModeChanged = { isIdle ->
                trace.add(if (isIdle) "native:WillSleep" else "native:DidWake")
                true
            },
            onSleepConfirmed = {
                val eff = lc.onDeviceIdleSleepConfirmed()
                if (eff.releaseWakeLocks) {
                    trace.add("locks:release")
                }
            },
            onWakeStarting = {
                val eff = lc.onDeviceIdleWakeStarting()
                if (eff.ensureWakeLocks) {
                    trace.add("locks:acquire")
                }
            },
        )

        // 1. Sleep: native WillSleep completes FIRST, then wake locks are released.
        assertTrue(dispatcher.dispatch(isWorkerActive = lc.engineActive, isIdle = true))
        assertEquals(listOf("native:WillSleep", "locks:release"), trace)
        assertTrue("worker stays active during reversible sleep", lc.engineActive)
        assertTrue(lc.sleeping)
        assertTrue(lc.inForeground)
        assertFalse("wake locks must be released during sleep", lc.wakeLocksHeld)

        // 2. Renewal tick during sleep is a clean no-op.
        assertFalse(
            "CPU wake-lock renewal must not fire while sleeping",
            lc.onWakeLockRenewalTick().renewCpuWakeLock,
        )

        // 3. ACTION_START while still sleeping keeps foreground without re-acquiring wake locks.
        val startWhileSleeping = lc.onActionStart(startId = 31, hasConfig = true, targetLabel = "192.0.2.10:8088")
        assertTrue(startWhileSleeping.ensureForeground)
        assertFalse(startWhileSleeping.ensureWakeLocks)
        assertFalse(startWhileSleeping.startEngine)
        assertTrue(lc.sleeping)
        assertFalse(lc.wakeLocksHeld)

        // 4. Wake: wake locks are re-acquired STRICTLY BEFORE DidWake goes out to native.
        trace.clear()
        assertTrue(dispatcher.dispatch(isWorkerActive = lc.engineActive, isIdle = false))
        assertEquals(listOf("locks:acquire", "native:DidWake"), trace)
        assertTrue(lc.engineActive)
        assertFalse(lc.sleeping)
        assertTrue(lc.wakeLocksHeld)
        assertTrue(lc.onWakeLockRenewalTick().renewCpuWakeLock)
    }

    @Test
    fun stopAndSelfExitDuringSleepCleanUpCompletelyAndAllowFreshStart() {
        val lc = WorkerServiceLifecycle()
        lc.onServiceCreated()
        lc.onActionStart(startId = 40, hasConfig = true, targetLabel = "192.0.2.10:8088")
        lc.onEngineStartResult(started = true)

        val sleepEff = lc.onDeviceIdleSleepConfirmed()
        assertTrue(sleepEff.releaseWakeLocks)
        assertFalse(sleepEff.clearEngine)
        assertTrue(lc.sleeping)
        assertFalse(lc.wakeLocksHeld)

        // Explicit stop during sleep clears sleeping, stops engine, leaves foreground, and stops self.
        val stopEff = lc.onStopRequested(stopStartId = 40)
        assertTrue(stopEff.stopEngine)
        assertTrue(stopEff.clearEngine)
        assertTrue(stopEff.releaseWakeLocks)
        assertTrue(stopEff.leaveForeground)
        assertEquals(40, stopEff.stopSelfStartId!!)
        assertFalse(lc.engineActive)
        assertFalse(lc.sleeping)
        assertFalse(lc.inForeground)
        assertFalse(lc.wakeLocksHeld)

        // Restart -> enter sleep again -> native thread self-exits during sleep.
        val restart = lc.onActionStart(startId = 41, hasConfig = true, targetLabel = "192.0.2.10:8088")
        assertTrue(restart.startEngine)
        assertTrue(restart.ensureWakeLocks)
        lc.onEngineStartResult(started = true)
        lc.onDeviceIdleSleepConfirmed()
        assertTrue(lc.sleeping)

        val exitView = WorkerStatusMapper.parseStatusJson(
            """{"status":"STOPPED","connection_state":"stopped","connected":false}""",
            "192.0.2.10:8088",
        )
        val selfExit = lc.onBridgePoll(nativeRunning = false, statusView = exitView)
        assertTrue(selfExit.clearEngine)
        assertTrue(selfExit.releaseWakeLocks)
        assertTrue(selfExit.leaveForeground)
        assertEquals(41, selfExit.stopSelfStartId!!)
        assertFalse(lc.engineActive)
        assertFalse(lc.sleeping)
        assertFalse(lc.inForeground)
        assertFalse(lc.wakeLocksHeld)
    }
}
