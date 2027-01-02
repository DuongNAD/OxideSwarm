package com.oxideswarm.worker.service

import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.wifi.WifiManager
import android.os.BatteryManager
import android.os.Binder
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import androidx.core.content.ContextCompat
import com.oxideswarm.worker.runner.*
import com.oxideswarm.worker.settings.SavedWorkerSettings
import com.oxideswarm.worker.settings.WorkerSettings
import com.oxideswarm.worker.util.SystemInfoHelper
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException

class OxideWorkerService : Service(), WorkerEngineListener {

    private val binder = LocalBinder()
    private val lifecycle = WorkerServiceLifecycle()
    private lateinit var notificationManager: WorkerNotificationManager
    private val wakeLockMonitor = Any()
    private var cpuWakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var multicastLock: WifiManager.MulticastLock? = null

    @Volatile
    private var activeEngine: WorkerEngine? = null

    // Current state caching
    private var currentSettings: SavedWorkerSettings? = null
    private var currentConfig: WorkerConfig? = null
    private var currentState: WorkerState = WorkerState.STOPPED
    private var currentMessage: String = "Service initialized"
    private var activeTasks: Int = 0
    private var totalExecutedTasks: Int = 0
    private var lastNotificationText: String = ""

    // 1-second status poller for nativeGetWorkerStatus() truth (AND-4)
    private val statusHandler = Handler(Looper.getMainLooper())
    private val statusPollRunnable = object : Runnable {
        override fun run() {
            if (!lifecycle.engineActive) return
            pollBridgeStatus()
            if (lifecycle.engineActive) {
                statusHandler.postDelayed(this, STATUS_POLL_INTERVAL_MS)
            }
        }
    }

    // Periodic CPU wake-lock renewal before its 24 h safety timeout expires (AND-3)
    private val wakeLockRenewRunnable = object : Runnable {
        override fun run() {
            val effect = lifecycle.onWakeLockRenewalTick()
            applyLifecycleEffect(effect)
            if (effect.renewCpuWakeLock) {
                statusHandler.postDelayed(this, WorkerServiceLifecycle.CPU_WAKE_LOCK_RENEW_INTERVAL_MS)
            }
        }
    }

    // Mobile telemetry cache and listeners
    private var batteryReceiver: BroadcastReceiver? = null
    private var deviceIdleReceiver: BroadcastReceiver? = null
    private var thermalListener: PowerManager.OnThermalStatusChangedListener? = null
    private val powerEventExecutor = Executors.newSingleThreadExecutor()
    private val deviceIdleDispatcher = DeviceIdleDispatcher(
        deliverIdleModeChanged = { isIdle ->
            OxideWorkerBridge.onDeviceIdleModeChanged(isIdle)
        },
        onSleepConfirmed = {
            // Release CPU, Wi-Fi, and Multicast wake locks and stop the renewal timer only AFTER
            // the native worker confirms sleep so the battery does not drain all night in Doze.
            val sleepEffect = lifecycle.onDeviceIdleSleepConfirmed()
            if (sleepEffect.releaseWakeLocks) {
                statusHandler.removeCallbacks(wakeLockRenewRunnable)
                releaseWakeLocks()
            }
        },
        onWakeStarting = {
            // Re-acquire CPU, Wi-Fi, and Multicast wake locks and restart the 12 h renewal timer
            // BEFORE DidWake goes out to the native worker.
            val wakeEffect = lifecycle.onDeviceIdleWakeStarting()
            if (wakeEffect.ensureWakeLocks) {
                acquireWakeLocks()
                scheduleCpuWakeLockRenewal()
            }
        },
    )
    private var currentBatteryPct: Int = -1
    private var currentBatteryTemp: Float = Float.NaN
    private var currentIsCharging: Boolean = false
    private var currentThermalThrottled: Boolean = false
    private var currentNetworkType: String = "unknown"

    // Callback listeners registered by UI (MainActivity)
    private val uiListeners = mutableListOf<WorkerServiceListener>()

    interface WorkerServiceListener {
        fun onStatusChanged(state: WorkerState, message: String, activeTasks: Int, totalTasks: Int)
        fun onLogReceived(line: String)
    }

    inner class LocalBinder : Binder() {
        fun getService(): OxideWorkerService = this@OxideWorkerService
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onCreate() {
        super.onCreate()
        Log.i(TAG, "OxideWorkerService onCreate - Elevating to Foreground Service")
        notificationManager = WorkerNotificationManager(this)

        // Acquire hardware locks to keep CPU and high-performance Wi-Fi alive
        acquireWakeLocks()

        // Setup real-time battery and thermal monitoring for Rust JNI injection
        setupTelemetryMonitoring()

        // Start Foreground immediately with initial notification to guarantee oom_score_adj <= 200
        startInForeground("Worker Initializing...", "Holding CPU wake-lock and high-performance Wi-Fi")
        lifecycle.onServiceCreated()
    }

    private fun getActiveNetworkType(): String {
        return try {
            val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
            val network = cm?.activeNetwork
            val caps = cm?.getNetworkCapabilities(network) ?: return "unknown"
            when {
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
                else -> "unknown"
            }
        } catch (e: Exception) {
            "unknown"
        }
    }

    private fun parseBatteryTempCelsius(intent: Intent): Float {
        if (!intent.hasExtra(BatteryManager.EXTRA_TEMPERATURE)) return Float.NaN
        val tempTenths = intent.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, Int.MIN_VALUE)
        if (tempTenths == Int.MIN_VALUE) return Float.NaN
        val tempC = tempTenths / 10.0f
        return if (tempC in -50.0f..120.0f) tempC else Float.NaN
    }

    private fun handleBatteryIntent(intent: Intent) {
        val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
        val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, -1)
        val pct = if (level >= 0 && scale > 0) (level * 100) / scale else -1
        val status = intent.getIntExtra(BatteryManager.EXTRA_STATUS, -1)
        val isCharging = status == BatteryManager.BATTERY_STATUS_CHARGING || status == BatteryManager.BATTERY_STATUS_FULL
        val batteryTemp = parseBatteryTempCelsius(intent)
        val netType = getActiveNetworkType()

        currentBatteryPct = pct
        currentIsCharging = isCharging
        currentBatteryTemp = batteryTemp
        currentNetworkType = netType
        OxideWorkerBridge.updateTelemetry(pct, isCharging, currentThermalThrottled, batteryTemp, netType)
    }

    private fun setupTelemetryMonitoring() {
        // 1. Battery State Monitoring
        batteryReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                if (intent != null) handleBatteryIntent(intent)
            }
        }
        val filter = IntentFilter(Intent.ACTION_BATTERY_CHANGED)
        val stickyIntent = ContextCompat.registerReceiver(
            this,
            batteryReceiver,
            filter,
            ContextCompat.RECEIVER_NOT_EXPORTED
        )
        if (stickyIntent != null) {
            handleBatteryIntent(stickyIntent)
        }

        // 2. Thermal Throttling Monitoring (API 29+)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            try {
                val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                thermalListener = PowerManager.OnThermalStatusChangedListener { status ->
                    val isThrottled = status >= PowerManager.THERMAL_STATUS_MODERATE
                    currentThermalThrottled = isThrottled
                    OxideWorkerBridge.updateTelemetry(
                        currentBatteryPct,
                        currentIsCharging,
                        isThrottled,
                        currentBatteryTemp,
                        currentNetworkType
                    )
                }
                pm.addThermalStatusListener(thermalListener!!)
            } catch (e: Exception) {
                Log.w(TAG, "Failed to register thermal status listener", e)
            }
        }

        // 3. Device Idle (Doze) Sleep/Wake Monitoring (AND-3, design 0128 AN3)
        deviceIdleReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                if (intent?.action != PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED) return
                val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
                val isIdle = pm.isDeviceIdleMode
                val active = lifecycle.engineActive && activeEngine === OxideWorkerBridge
                if (!active) return

                val pendingResult = goAsync()
                try {
                    powerEventExecutor.execute {
                        try {
                            val delivered = deviceIdleDispatcher.dispatch(
                                isWorkerActive = lifecycle.engineActive && activeEngine === OxideWorkerBridge,
                                isIdle = isIdle
                            )
                            if (delivered) {
                                Log.i(TAG, "Delivered Android device idle transition (isIdle=$isIdle) to native worker")
                                statusHandler.post { pollBridgeStatus() }
                            }
                        } catch (e: Throwable) {
                            Log.w(TAG, "Failed delivering device idle transition (isIdle=$isIdle)", e)
                        } finally {
                            pendingResult.finish()
                        }
                    }
                } catch (_: RejectedExecutionException) {
                    pendingResult.finish()
                }
            }
        }
        ContextCompat.registerReceiver(
            this,
            deviceIdleReceiver,
            IntentFilter(PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED),
            ContextCompat.RECEIVER_NOT_EXPORTED
        )
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action ?: ACTION_START

        when (action) {
            ACTION_STOP -> {
                Log.i(TAG, "Received ACTION_STOP - terminating worker")
                stopWorkerService(stopStartId = startId)
                return START_NOT_STICKY
            }
            ACTION_START -> {
                // Always load from unified WorkerSettings (handles normal start, boot start, and
                // empty START_STICKY resurrections identically; never carries secrets in Intents).
                val settings = WorkerSettings.fromContext(this).load(
                    defaultWorkerName = SystemInfoHelper.getDefaultWorkerName(),
                    defaultCores = SystemInfoHelper.getAvailableCores(),
                    defaultRamMb = SystemInfoHelper.getTotalRamMb(this)
                )
                val config = settings.toWorkerConfig()
                val targetLabel = settings.redactedTarget()
                currentSettings = settings
                if (config == null) {
                    currentConfig = null
                }

                // Always re-enter foreground and re-acquire locks at the top of ACTION_START so a
                // bound service restarted after notification Stop satisfies startForegroundService.
                val startEffect = lifecycle.onActionStart(
                    startId = startId,
                    hasConfig = config != null,
                    targetLabel = targetLabel,
                )
                applyLifecycleEffect(startEffect)
                if (config == null) {
                    Log.w(TAG, "${startEffect.reportedMessage}; refusing to start worker")
                    return START_NOT_STICKY
                }
                if (startEffect.startEngine) {
                    startWorkerEngine(config, targetLabel)
                }
                // Resync device-idle state in case Android dropped a broadcast while asleep.
                syncDeviceIdleState()
            }
        }

        // START_STICKY tells OS to resurrect the service if it ever terminates under RAM pressure;
        // on resurrection `intent` is null and WorkerSettings reloads the exact saved configuration.
        return if (lifecycle.engineActive) START_STICKY else START_NOT_STICKY
    }

    /**
     * Queries `PowerManager.isDeviceIdleMode` and routes it through [deviceIdleDispatcher] so a
     * missed Doze broadcast cannot leave the worker asleep after waking (design 0128 AN3).
     */
    fun syncDeviceIdleState() {
        val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
        val isIdle = pm.isDeviceIdleMode
        if (!(lifecycle.engineActive && activeEngine === OxideWorkerBridge)) return
        try {
            powerEventExecutor.execute {
                try {
                    val delivered = deviceIdleDispatcher.dispatch(
                        isWorkerActive = lifecycle.engineActive && activeEngine === OxideWorkerBridge,
                        isIdle = isIdle
                    )
                    if (delivered) {
                        Log.i(TAG, "Synced Android device idle state (isIdle=$isIdle) to native worker")
                        statusHandler.post { pollBridgeStatus() }
                    }
                } catch (e: Throwable) {
                    Log.w(TAG, "Failed syncing device idle state (isIdle=$isIdle)", e)
                }
            }
        } catch (_: RejectedExecutionException) {
            // Service is tearing down; ignore.
        }
    }

    private fun applyLifecycleEffect(effect: ServiceLifecycleEffect) {
        if (effect.ensureForeground) {
            val title = effect.notificationTitle ?: "Worker Initializing..."
            val detail = effect.notificationDetail ?: "Holding CPU wake-lock and high-performance Wi-Fi"
            startInForeground(title, detail)
            lastNotificationText = "$title\n$detail"
        }
        if (effect.ensureWakeLocks) {
            acquireWakeLocks()
            scheduleCpuWakeLockRenewal()
        }
        if (effect.renewCpuWakeLock) {
            renewCpuWakeLock()
        }
        if (effect.stopEngine) {
            statusHandler.removeCallbacks(statusPollRunnable)
            statusHandler.removeCallbacks(wakeLockRenewRunnable)
            deviceIdleDispatcher.reset()
            activeEngine?.stop()
            activeEngine = null
        }
        if (effect.clearEngine) {
            statusHandler.removeCallbacks(statusPollRunnable)
            statusHandler.removeCallbacks(wakeLockRenewRunnable)
            deviceIdleDispatcher.reset()
            activeEngine = null
        }
        if (effect.releaseWakeLocks) {
            statusHandler.removeCallbacks(wakeLockRenewRunnable)
            releaseWakeLocks()
        }
        if (effect.leaveForeground) {
            lastNotificationText = ""
            stopForeground(STOP_FOREGROUND_REMOVE)
        }
        if (!effect.ensureForeground && effect.notificationTitle != null && effect.notificationDetail != null) {
            val notifKey = "${effect.notificationTitle}\n${effect.notificationDetail}"
            if (notifKey != lastNotificationText) {
                lastNotificationText = notifKey
                notificationManager.updateNotification(effect.notificationTitle, effect.notificationDetail)
            }
        }
        if (effect.reportedState != null && effect.reportedMessage != null) {
            currentState = effect.reportedState
            currentMessage = effect.reportedMessage
            notifyStateChanged(currentState, currentMessage)
        }
        effect.stopSelfStartId?.let { id ->
            stopSelf(id)
        }
    }

    private fun acquireWakeLocks() {
        synchronized(wakeLockMonitor) {
            try {
                if (cpuWakeLock?.isHeld != true) {
                    val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                    cpuWakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "OxideSwarm::CpuWakeLock").apply {
                        setReferenceCounted(false)
                        acquire(WorkerServiceLifecycle.CPU_WAKE_LOCK_TIMEOUT_MS)
                    }
                    Log.i(TAG, "Acquired PARTIAL_WAKE_LOCK (OxideSwarm::CpuWakeLock)")
                }
            } catch (e: Exception) {
                Log.e(TAG, "Failed to acquire CPU wake lock", e)
            }

            try {
                if (wifiLock?.isHeld != true) {
                    val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                    var lock: WifiManager.WifiLock? = null
                    if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.Q) {
                        try {
                            lock = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "OxideSwarm::WifiLock").apply {
                                setReferenceCounted(false)
                                acquire()
                            }
                            Log.i(TAG, "Acquired WifiLock (WIFI_MODE_FULL_LOW_LATENCY)")
                        } catch (e: Exception) {
                            Log.w(TAG, "Failed to acquire WIFI_MODE_FULL_LOW_LATENCY, falling back to WIFI_MODE_FULL_HIGH_PERF", e)
                        }
                    }
                    if (lock == null) {
                        @Suppress("DEPRECATION")
                        lock = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "OxideSwarm::WifiLock").apply {
                            setReferenceCounted(false)
                            acquire()
                        }
                        Log.i(TAG, "Acquired WifiLock (WIFI_MODE_FULL_HIGH_PERF)")
                    }
                    wifiLock = lock
                }
            } catch (e: Exception) {
                Log.e(TAG, "Failed to acquire Wi-Fi lock", e)
            }

            try {
                if (multicastLock?.isHeld != true) {
                    val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
                    multicastLock = wm.createMulticastLock("OxideSwarm::ServiceMulticastLock").apply {
                        setReferenceCounted(false)
                        acquire()
                    }
                    Log.i(TAG, "Acquired MulticastLock for background UDP discovery")
                }
            } catch (e: Exception) {
                Log.w(TAG, "Failed to acquire MulticastLock", e)
            }
            Unit
        }
    }

    private fun scheduleCpuWakeLockRenewal() {
        statusHandler.removeCallbacks(wakeLockRenewRunnable)
        statusHandler.postDelayed(
            wakeLockRenewRunnable,
            WorkerServiceLifecycle.CPU_WAKE_LOCK_RENEW_INTERVAL_MS
        )
    }

    private fun renewCpuWakeLock() {
        synchronized(wakeLockMonitor) {
            try {
                val lock = cpuWakeLock ?: run {
                    val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                    pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "OxideSwarm::CpuWakeLock").also {
                        it.setReferenceCounted(false)
                        cpuWakeLock = it
                    }
                }
                // Non-reference-counted WakeLock: re-calling acquire(timeout) resets the 24 h timeout
                // cleanly without stacking extra reference counts.
                lock.acquire(WorkerServiceLifecycle.CPU_WAKE_LOCK_TIMEOUT_MS)
                Log.i(TAG, "Renewed PARTIAL_WAKE_LOCK (OxideSwarm::CpuWakeLock) for 24h")
            } catch (e: Exception) {
                Log.e(TAG, "Failed to renew CPU wake lock", e)
            }
            Unit
        }
    }

    private fun releaseWakeLocks() {
        synchronized(wakeLockMonitor) {
            try {
                cpuWakeLock?.let {
                    if (it.isHeld) {
                        it.release()
                        Log.i(TAG, "Released CPU wake lock")
                    }
                }
            } catch (e: Exception) {
                Log.e(TAG, "Error releasing CPU wake lock", e)
            }

            try {
                wifiLock?.let {
                    if (it.isHeld) {
                        it.release()
                        Log.i(TAG, "Released Wi-Fi lock")
                    }
                }
            } catch (e: Exception) {
                Log.e(TAG, "Error releasing Wi-Fi lock", e)
            }

            try {
                multicastLock?.let {
                    if (it.isHeld) {
                        it.release()
                        Log.i(TAG, "Released MulticastLock")
                    }
                }
            } catch (e: Exception) {
                Log.e(TAG, "Error releasing MulticastLock", e)
            }
            Unit
        }
    }

    private fun startInForeground(title: String, content: String) {
        val notification = notificationManager.buildNotification(title, content)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) { // Android 14+
            startForeground(
                WorkerNotificationManager.NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
            )
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) { // Android 10+
            startForeground(
                WorkerNotificationManager.NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
            )
        } else {
            startForeground(WorkerNotificationManager.NOTIFICATION_ID, notification)
        }
    }

    private fun startWorkerEngine(config: WorkerConfig, targetLabel: String) {
        currentConfig = config
        deviceIdleDispatcher.reset()

        val storageCtx = WorkerSettings.deviceProtectedContext(this)
        // Choose optimal engine: In-Process JNI if available (immune to PPK), or ManagedProcessRunner
        val engine: WorkerEngine = if (OxideWorkerBridge.isAvailable()) {
            Log.i(TAG, "Using In-Process JNI Engine (liboxideworker.so)")
            // The default sandbox location (/data/local/tmp) is closed to apps, and the in-process
            // worker refuses to start without a writable one.
            val sandboxDir = File(storageCtx.cacheDir, "sandboxes").apply { mkdirs() }
            val workerIdFile = File(storageCtx.filesDir, "worker_id")
            OxideWorkerBridge.setSandboxDir(sandboxDir.absolutePath)
            OxideWorkerBridge.setWorkerIdFile(workerIdFile.absolutePath)
            OxideWorkerBridge
        } else {
            Log.i(TAG, "Using ManagedProcessRunner (Binary Executor)")
            ManagedProcessRunner(this)
        }
        activeEngine = engine

        val statusText = "Starting | $targetLabel"
        val details = "Node: ${config.workerName} | Cores: ${config.cores} | Engine: ${engine.getEngineName()}"
        notificationManager.updateNotification(statusText, details)
        lastNotificationText = "$statusText\n$details"

        val started = engine.start(config, this)
        val failureReason = if (!started && engine === OxideWorkerBridge) {
            WorkerStatusMapper.parseStatusJson(OxideWorkerBridge.getWorkerStatus(), targetLabel).detail
        } else {
            currentMessage.takeIf { !started }
        }
        val resultEffect = lifecycle.onEngineStartResult(started = started, failureReason = failureReason)
        applyLifecycleEffect(resultEffect)
        if (started && engine === OxideWorkerBridge) {
            statusHandler.removeCallbacks(statusPollRunnable)
            statusHandler.postDelayed(statusPollRunnable, STATUS_POLL_INTERVAL_MS)
        }
    }

    private fun pollBridgeStatus() {
        if (activeEngine !== OxideWorkerBridge) return
        val targetLabel = currentSettings?.redactedTarget() ?: "master"
        val statusJson = OxideWorkerBridge.getWorkerStatus()
        val nativeRunning = OxideWorkerBridge.isRunning()
        val view = WorkerStatusMapper.parseStatusJson(statusJson, targetLabel)
        activeTasks = view.activeTasks
        totalExecutedTasks = view.totalTasks

        val pollEffect = lifecycle.onBridgePoll(nativeRunning = nativeRunning, statusView = view)
        applyLifecycleEffect(pollEffect)
    }

    fun stopWorkerService(stopStartId: Int? = lifecycle.latestStartId) {
        statusHandler.removeCallbacks(statusPollRunnable)
        val stopEffect = lifecycle.onStopRequested(stopStartId = stopStartId)
        applyLifecycleEffect(stopEffect)
    }

    // Engine Listener Callbacks
    override fun onStateChanged(state: WorkerState, message: String) {
        currentState = state
        currentMessage = message

        if (lifecycle.inForeground) {
            val target = currentSettings?.redactedTarget() ?: "master"
            val statusText = when (state) {
                WorkerState.RUNNING -> "Connected | $target"
                WorkerState.STARTING -> "Starting | $target"
                WorkerState.STOPPED -> "Stopped"
                WorkerState.ERROR -> "Error | $target"
            }

            val details = if (state == WorkerState.ERROR) {
                message
            } else {
                "Active Tasks: $activeTasks | Started: $totalExecutedTasks | PID: ${SystemInfoHelper.getCurrentPid()}"
            }
            val notifKey = "$statusText\n$details"
            if (notifKey != lastNotificationText) {
                lastNotificationText = notifKey
                notificationManager.updateNotification(statusText, details)
            }
        }

        notifyStateChanged(state, message)
    }

    override fun onLogLine(line: String) {
        synchronized(uiListeners) {
            for (listener in uiListeners) {
                listener.onLogReceived(line)
            }
        }
    }

    override fun onStatsUpdated(activeTasks: Int, totalExecuted: Int) {
        this.activeTasks = activeTasks
        this.totalExecutedTasks = totalExecuted

        if (lifecycle.inForeground) {
            val master = currentSettings?.redactedTarget() ?: currentConfig?.masterAddress ?: ""
            val statusText = "Active | Tasks: $activeTasks | Master: $master"
            val details = "Total Executed: $totalExecuted | Cores: ${currentConfig?.cores ?: 0}"
            val notifKey = "$statusText\n$details"
            if (notifKey != lastNotificationText) {
                lastNotificationText = notifKey
                notificationManager.updateNotification(statusText, details)
            }
        }

        synchronized(uiListeners) {
            for (listener in uiListeners) {
                listener.onStatusChanged(currentState, currentMessage, activeTasks, totalExecutedTasks)
            }
        }
    }

    private fun notifyStateChanged(state: WorkerState, message: String) {
        synchronized(uiListeners) {
            for (listener in uiListeners) {
                listener.onStatusChanged(state, message, activeTasks, totalExecutedTasks)
            }
        }
    }

    fun registerUiListener(listener: WorkerServiceListener) {
        synchronized(uiListeners) {
            if (!uiListeners.contains(listener)) {
                uiListeners.add(listener)
            }
            // Emit current state immediately
            listener.onStatusChanged(currentState, currentMessage, activeTasks, totalExecutedTasks)
        }
    }

    fun unregisterUiListener(listener: WorkerServiceListener) {
        synchronized(uiListeners) {
            uiListeners.remove(listener)
        }
    }

    fun isWorkerRunning(): Boolean = lifecycle.engineActive
    fun getCurrentConfig(): WorkerConfig? = currentConfig

    override fun onDestroy() {
        Log.i(TAG, "OxideWorkerService onDestroy")
        stopWorkerService(stopStartId = null)

        batteryReceiver?.let {
            try {
                unregisterReceiver(it)
            } catch (e: Exception) {
                Log.w(TAG, "Error unregistering battery receiver", e)
            }
            batteryReceiver = null
        }

        deviceIdleReceiver?.let {
            try {
                unregisterReceiver(it)
            } catch (e: Exception) {
                Log.w(TAG, "Error unregistering device idle receiver", e)
            }
            deviceIdleReceiver = null
        }
        powerEventExecutor.shutdownNow()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && thermalListener != null) {
            try {
                val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
                pm.removeThermalStatusListener(thermalListener!!)
            } catch (e: Exception) {
                Log.w(TAG, "Error removing thermal listener", e)
            }
            thermalListener = null
        }

        super.onDestroy()
    }

    companion object {
        private const val TAG = "OxideWorkerService"
        private const val STATUS_POLL_INTERVAL_MS = 1000L

        const val ACTION_START = "com.oxideswarm.worker.action.START"
        const val ACTION_STOP = "com.oxideswarm.worker.action.STOP"

        fun startService(context: Context) {
            val intent = Intent(context, OxideWorkerService::class.java).apply {
                action = ACTION_START
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        fun stopService(context: Context) {
            val intent = Intent(context, OxideWorkerService::class.java).apply {
                action = ACTION_STOP
            }
            context.startService(intent)
        }
    }
}
