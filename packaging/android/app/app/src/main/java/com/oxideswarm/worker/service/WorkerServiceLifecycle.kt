package com.oxideswarm.worker.service

import com.oxideswarm.worker.runner.WorkerConnectionState
import com.oxideswarm.worker.runner.WorkerState
import com.oxideswarm.worker.runner.WorkerStatusView

/**
 * Pure-Kotlin plan of side effects that [OxideWorkerService] must execute for each lifecycle
 * transition (design 0128 AN2). Keeping this logic free of Android framework imports lets JVM
 * unit tests verify every self-exit, notification-stop-then-restart, and failed-start path.
 */
data class ServiceLifecycleEffect(
    val ensureForeground: Boolean = false,
    val ensureWakeLocks: Boolean = false,
    val startEngine: Boolean = false,
    val stopEngine: Boolean = false,
    val releaseWakeLocks: Boolean = false,
    val leaveForeground: Boolean = false,
    val stopSelfStartId: Int? = null,
    val notificationTitle: String? = null,
    val notificationDetail: String? = null,
    val reportedState: WorkerState? = null,
    val reportedMessage: String? = null,
)

/**
 * Pure-Kotlin state machine governing [OxideWorkerService] lifecycle transitions:
 * 1. Self-exit recovery: when the native worker thread exits on its own (`nativeRunning == false`),
 *    clears `engineActive`, releases wake locks, leaves foreground, and surfaces the reason so a
 *    subsequent Start actually restarts the worker.
 * 2. Bound-service Stop-then-Start: every `ACTION_START` re-enters foreground and re-acquires wake
 *    locks (even when `BIND_AUTO_CREATE` kept the service instance alive after `ACTION_STOP`), and
 *    stopping uses `stopSelf(startId)` so a newer start is not torn down.
 * 3. Failed start cleanup: when `engine.start(...)` returns `false`, or when config is missing,
 *    or when `stopWorkerService()` is called while already idle, always releases wake locks and
 *    leaves foreground so the phone is never kept awake.
 */
class WorkerServiceLifecycle {
    var engineActive: Boolean = false
        private set

    var inForeground: Boolean = false
        private set

    var wakeLocksHeld: Boolean = false
        private set

    var latestStartId: Int? = null
        private set

    fun onServiceCreated() {
        inForeground = true
        wakeLocksHeld = true
    }

    /**
     * Handles `ACTION_START` with [startId]. Always ensures foreground promotion and wake locks at
     * the top of the command (safe to call repeatedly; required when the Activity remained bound
     * across an earlier notification Stop).
     */
    fun onActionStart(
        startId: Int,
        hasConfig: Boolean,
        targetLabel: String,
    ): ServiceLifecycleEffect {
        latestStartId = startId
        if (!hasConfig) {
            inForeground = false
            wakeLocksHeld = false
            engineActive = false
            return ServiceLifecycleEffect(
                ensureForeground = true,
                ensureWakeLocks = false,
                startEngine = false,
                releaseWakeLocks = true,
                leaveForeground = true,
                stopSelfStartId = startId,
                reportedState = WorkerState.ERROR,
                reportedMessage = "Not configured: set a master address or P2P ticket first",
            )
        }

        val wasActive = engineActive
        inForeground = true
        wakeLocksHeld = true
        engineActive = true

        return if (wasActive) {
            ServiceLifecycleEffect(
                ensureForeground = true,
                ensureWakeLocks = true,
                startEngine = false,
            )
        } else {
            ServiceLifecycleEffect(
                ensureForeground = true,
                ensureWakeLocks = true,
                startEngine = true,
                notificationTitle = "Starting | $targetLabel",
                notificationDetail = "Connecting to $targetLabel...",
            )
        }
    }

    /**
     * Handles the synchronous return value of `engine.start(config, listener)`.
     * On failure (`started == false`), immediately clears `engineActive`, releases wake locks,
     * leaves foreground, and stops the service for [latestStartId].
     */
    fun onEngineStartResult(
        started: Boolean,
        failureReason: String? = null,
    ): ServiceLifecycleEffect {
        if (started) {
            engineActive = true
            return ServiceLifecycleEffect()
        }
        engineActive = false
        inForeground = false
        wakeLocksHeld = false
        return ServiceLifecycleEffect(
            releaseWakeLocks = true,
            leaveForeground = true,
            stopSelfStartId = latestStartId,
            reportedState = WorkerState.ERROR,
            reportedMessage = failureReason?.takeIf { it.isNotBlank() } ?: "Worker failed to start",
        )
    }

    /**
     * Handles one 1-second poll of the native worker bridge.
     *
     * If the native worker thread exited on its own (`!nativeRunning`) while `engineActive` was
     * still `true`, resets `engineActive = false`, releases wake locks, leaves foreground, stops
     * the service (`stopSelf(startId)`), and surfaces the exit reason on screen.
     */
    fun onBridgePoll(
        nativeRunning: Boolean,
        statusView: WorkerStatusView,
    ): ServiceLifecycleEffect {
        if (!engineActive) {
            return ServiceLifecycleEffect()
        }
        if (!nativeRunning) {
            engineActive = false
            inForeground = false
            wakeLocksHeld = false
            val finalState = if (statusView.connectionState == WorkerConnectionState.REFUSED) {
                WorkerState.ERROR
            } else {
                statusView.workerState
            }
            return ServiceLifecycleEffect(
                releaseWakeLocks = true,
                leaveForeground = true,
                stopSelfStartId = latestStartId,
                reportedState = finalState,
                reportedMessage = statusView.detail,
            )
        }
        return ServiceLifecycleEffect(
            notificationTitle = statusView.notificationTitle,
            notificationDetail = statusView.notificationDetail,
            reportedState = statusView.workerState,
            reportedMessage = statusView.detail,
        )
    }

    /**
     * Handles explicit stop (`ACTION_STOP` from notification or [OxideWorkerService.stopWorkerService]).
     * Always releases wake locks and leaves foreground, even if `engineActive` was already `false`.
     */
    fun onStopRequested(stopStartId: Int? = latestStartId): ServiceLifecycleEffect {
        val hadEngine = engineActive
        engineActive = false
        inForeground = false
        wakeLocksHeld = false
        return ServiceLifecycleEffect(
            stopEngine = hadEngine,
            releaseWakeLocks = true,
            leaveForeground = true,
            stopSelfStartId = stopStartId,
            reportedState = WorkerState.STOPPED,
            reportedMessage = "Worker stopped",
        )
    }
}
