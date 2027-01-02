package com.oxideswarm.worker.runner

import android.util.Log

object OxideWorkerBridge : WorkerEngine {
    private const val TAG = "OxideWorkerBridge"
    private var isLibraryAvailable = false
    private var activeListener: WorkerEngineListener? = null
    private var running = false

    init {
        try {
            System.loadLibrary("oxideworker")
            isLibraryAvailable = true
            Log.i(TAG, "Native library 'liboxideworker.so' loaded successfully via JNI")
        } catch (e: UnsatisfiedLinkError) {
            isLibraryAvailable = false
            Log.w(TAG, "Native library 'liboxideworker.so' not found in apk jniLibs. Fallback to ManagedProcessRunner is enabled.", e)
        }
    }

    fun isAvailable(): Boolean = isLibraryAvailable

    override fun getEngineName(): String = if (isLibraryAvailable) "In-Process JNI" else "JNI (Unavailable)"

    override fun isRunning(): Boolean {
        if (!isLibraryAvailable) return false
        return try {
            nativeIsRunning()
        } catch (e: Throwable) {
            running
        }
    }

    /**
     * Tells the native worker where to persist its worker UUID (inside app private storage, e.g.
     * `<filesDir>/worker_id`) so restarts and reboots keep the same `worker_id` (`AND-2`).
     */
    fun setWorkerIdFile(path: String): Boolean {
        if (!isLibraryAvailable) return false
        return try {
            nativeSetWorkerIdFile(path)
        } catch (e: Throwable) {
            Log.w(TAG, "Exception in nativeSetWorkerIdFile (older liboxideworker.so?)", e)
            false
        }
    }

    /**
     * Tells the native worker where to create task sandboxes (use a directory inside the app's
     * cache dir). Call it before [start]: without it the worker falls back to /data/local/tmp,
     * which an app cannot write, and refuses to start.
     */
    fun setSandboxDir(path: String): Boolean {
        if (!isLibraryAvailable) return false
        return try {
            nativeSetSandboxDir(path)
        } catch (e: Throwable) {
            Log.w(TAG, "Exception in nativeSetSandboxDir (older liboxideworker.so?)", e)
            false
        }
    }

    /**
     * Sets the shared cluster secret for worker authentication against the Master node.
     * Accepts either a hex string (at least 32 hex chars / 16 bytes) or a file path to a secret file.
     * Call it before [start].
     */
    fun setClusterSecret(secret: String): Boolean {
        if (!isLibraryAvailable) return false
        return try {
            nativeSetClusterSecret(secret)
        } catch (e: Throwable) {
            Log.w(TAG, "Exception in nativeSetClusterSecret", e)
            false
        }
    }

    /** The reason the native worker gave for not starting, from its status JSON ("ERROR: ..."). */
    private fun startFailureReason(): String {
        return try {
            val status = org.json.JSONObject(nativeGetWorkerStatus()).optString("status", "")
            if (status.startsWith("ERROR")) status else "JNI nativeStartWorker failed"
        } catch (e: Throwable) {
            "JNI nativeStartWorker failed"
        }
    }

    override fun start(config: WorkerConfig, listener: WorkerEngineListener): Boolean {
        if (!isLibraryAvailable) {
            listener.onStateChanged(WorkerState.ERROR, "Native JNI library not loaded")
            return false
        }
        activeListener = listener
        listener.onStateChanged(WorkerState.STARTING, "Initializing Rust Tokio runtime in-process...")

        // Always hand the secret over: a blank one clears a secret left from an earlier start in
        // this process, and one the library rejects stops the start instead of letting the worker
        // connect without it.
        val secret = config.clusterSecret?.trim().orEmpty()
        if (secret.isEmpty()) {
            setClusterSecret("")
        } else if (!setClusterSecret(secret)) {
            val status = startFailureReason()
            val reason = if (status.startsWith("ERROR")) status else "Cluster secret could not be set"
            listener.onStateChanged(WorkerState.ERROR, reason)
            return false
        }

        return try {
            val started = nativeStartWorker(
                masterAddr = config.masterAddress,
                p2pTicket = config.p2pTicket ?: "",
                workerName = config.workerName,
                cores = config.cores,
                ramMb = config.ramMb,
                simulateGpu = config.simulateGpu,
                heartbeatIntervalSecs = config.heartbeatIntervalSecs
            )
            if (started) {
                running = true
                // AND-4: do not claim RUNNING before the worker has actually registered with
                // the master. Service/UI polling of nativeGetWorkerStatus() advances to RUNNING
                // once registration succeeds.
                listener.onStateChanged(WorkerState.STARTING, "Connecting to master...")
            } else {
                listener.onStateChanged(WorkerState.ERROR, startFailureReason())
            }
            started
        } catch (e: Throwable) {
            Log.e(TAG, "Exception in nativeStartWorker", e)
            listener.onStateChanged(WorkerState.ERROR, "JNI exception: ${e.message}")
            false
        }
    }

    override fun stop() {
        if (!isLibraryAvailable || !running) return
        try {
            nativeStopWorker()
        } catch (e: Throwable) {
            Log.e(TAG, "Exception in nativeStopWorker", e)
        } finally {
            running = false
            activeListener?.onStateChanged(WorkerState.STOPPED, "Worker stopped gracefully")
            activeListener = null
        }
    }

    fun updateTelemetry(
        batteryPct: Int,
        isCharging: Boolean,
        thermalThrottled: Boolean,
        batteryTemperature: Float = Float.NaN,
        networkType: String = "unknown"
    ): Boolean {
        if (!isLibraryAvailable) return false
        return try {
            nativeUpdateTelemetryDetailed(
                batteryPct,
                isCharging,
                thermalThrottled,
                batteryTemperature,
                networkType
            )
        } catch (e: Throwable) {
            try {
                nativeUpdateTelemetry(batteryPct, isCharging, thermalThrottled)
            } catch (e2: Throwable) {
                Log.w(TAG, "Exception in nativeUpdateTelemetry", e2)
                false
            }
        }
    }

    fun getWorkerStatus(): String {
        if (!isLibraryAvailable) return "{}"
        return try {
            nativeGetWorkerStatus()
        } catch (e: Throwable) {
            "{}"
        }
    }

    fun discoverMaster(timeoutMs: Long = 2500): String {
        if (!isLibraryAvailable) return "{}"
        return try {
            nativeDiscoverMaster(timeoutMs)
        } catch (e: Throwable) {
            Log.w(TAG, "Exception in nativeDiscoverMaster", e)
            "{}"
        }
    }

    /**
     * Triggers reversible pre-sleep task evacuation (`SystemPowerEvent::WillSleep`, `AND-3`).
     * Never permanently shuts down the worker; call [onDeviceIdleModeChanged] with `false` on wake
     * so the worker reconnects with the same `worker_id`.
     */
    fun triggerFastEvacuation(reason: String = "system sleep"): Boolean {
        if (!isLibraryAvailable) return false
        return try {
            nativeTriggerFastEvacuation(reason)
        } catch (e: Throwable) {
            Log.w(TAG, "Exception in nativeTriggerFastEvacuation", e)
            false
        }
    }

    /**
     * Forwards Android `PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED` into the native worker's
     * `SystemPowerEvent` stream (`AND-3`, design 0128 AN3).
     */
    fun onDeviceIdleModeChanged(isIdle: Boolean): Boolean {
        if (!isLibraryAvailable) return false
        return try {
            nativeOnDeviceIdleModeChanged(isIdle)
        } catch (e: Throwable) {
            Log.w(TAG, "Exception in nativeOnDeviceIdleModeChanged", e)
            false
        }
    }

    // Callbacks invoked from native C/Rust thread via JNI
    @JvmStatic
    fun onNativeLog(level: String, message: String) {
        val logLine = "[$level] $message"
        Log.d(TAG, logLine)
        activeListener?.onLogLine(logLine)
    }

    @JvmStatic
    fun onNativeStatusUpdate(activeTasks: Int, totalTasks: Int) {
        activeListener?.onStatsUpdated(activeTasks, totalTasks)
    }

    // Native declarations matching C-ABI exports
    private external fun nativeStartWorker(
        masterAddr: String,
        p2pTicket: String,
        workerName: String,
        cores: Int,
        ramMb: Long,
        simulateGpu: Boolean,
        heartbeatIntervalSecs: Long
    ): Boolean

    private external fun nativeSetSandboxDir(sandboxDir: String): Boolean

    private external fun nativeSetWorkerIdFile(idFilePath: String): Boolean

    external fun nativeSetClusterSecret(clusterSecret: String): Boolean

    private external fun nativeStopWorker(): Boolean

    private external fun nativeIsRunning(): Boolean

    private external fun nativeGetWorkerStatus(): String

    private external fun nativeDiscoverMaster(timeoutMs: Long): String

    private external fun nativeTriggerFastEvacuation(reason: String): Boolean

    private external fun nativeOnDeviceIdleModeChanged(isIdle: Boolean): Boolean

    private external fun nativeUpdateTelemetry(
        batteryPct: Int,
        isCharging: Boolean,
        thermalThrottled: Boolean
    ): Boolean

    private external fun nativeUpdateTelemetryDetailed(
        batteryPct: Int,
        isCharging: Boolean,
        thermalThrottled: Boolean,
        batteryTemperature: Float,
        networkType: String
    ): Boolean
}
