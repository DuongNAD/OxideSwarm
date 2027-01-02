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
import java.util.concurrent.atomic.AtomicBoolean

class OxideWorkerService : Service(), WorkerEngineListener {

    private val binder = LocalBinder()
    private lateinit var notificationManager: WorkerNotificationManager
    private var cpuWakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var multicastLock: WifiManager.MulticastLock? = null

    private var activeEngine: WorkerEngine? = null
    private val isRunning = AtomicBoolean(false)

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
            if (!isRunning.get()) return
            pollBridgeStatus()
            statusHandler.postDelayed(this, STATUS_POLL_INTERVAL_MS)
        }
    }

    // Mobile telemetry cache and listeners
    private var batteryReceiver: BroadcastReceiver? = null
    private var deviceIdleReceiver: BroadcastReceiver? = null
    private var thermalListener: PowerManager.OnThermalStatusChangedListener? = null
    private val powerEventExecutor = Executors.newSingleThreadExecutor()
    private val deviceIdleDispatcher = DeviceIdleDispatcher { isIdle ->
        OxideWorkerBridge.onDeviceIdleModeChanged(isIdle)
    }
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
                val active = isRunning.get() && activeEngine === OxideWorkerBridge
                if (!active) return

                val pendingResult = goAsync()
                try {
                    powerEventExecutor.execute {
                        try {
                            val delivered = deviceIdleDispatcher.dispatch(
                                isWorkerActive = isRunning.get() && activeEngine === OxideWorkerBridge,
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
                stopWorkerService()
                stopSelf()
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
                if (config == null) {
                    val msg = "Not configured: set a master address or P2P ticket first"
                    Log.w(TAG, "$msg; refusing to start worker")
                    currentSettings = settings
                    currentConfig = null
                    currentState = WorkerState.ERROR
                    currentMessage = msg
                    notifyStateChanged(currentState, currentMessage)
                    releaseWakeLocks()
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    stopSelf()
                    return START_NOT_STICKY
                }
                currentSettings = settings
                startWorkerEngine(config, settings.redactedTarget())
            }
        }

        // START_STICKY tells OS to resurrect the service if it ever terminates under RAM pressure;
        // on resurrection `intent` is null and WorkerSettings reloads the exact saved configuration.
        return START_STICKY
    }

    private fun acquireWakeLocks() {
        try {
            val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
            cpuWakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "OxideSwarm::CpuWakeLock").apply {
                setReferenceCounted(false)
                acquire(24 * 60 * 60 * 1000L) // Safety timeout 24h
            }
            Log.i(TAG, "Acquired PARTIAL_WAKE_LOCK (OxideSwarm::CpuWakeLock)")
        } catch (e: Exception) {
            Log.e(TAG, "Failed to acquire CPU wake lock", e)
        }

        try {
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
        } catch (e: Exception) {
            Log.e(TAG, "Failed to acquire Wi-Fi lock", e)
        }

        try {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            multicastLock = wm.createMulticastLock("OxideSwarm::ServiceMulticastLock").apply {
                setReferenceCounted(false)
                acquire()
            }
            Log.i(TAG, "Acquired MulticastLock for background UDP discovery")
        } catch (e: Exception) {
            Log.w(TAG, "Failed to acquire MulticastLock", e)
        }
    }

    private fun releaseWakeLocks() {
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
        if (isRunning.get()) {
            Log.i(TAG, "Worker engine is already active")
            return
        }

        currentConfig = config
        isRunning.set(true)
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

        val started = engine.start(config, this)
        if (started && engine === OxideWorkerBridge) {
            statusHandler.removeCallbacks(statusPollRunnable)
            statusHandler.postDelayed(statusPollRunnable, STATUS_POLL_INTERVAL_MS)
        } else if (!started) {
            isRunning.set(false)
        }
    }

    private fun pollBridgeStatus() {
        if (activeEngine !== OxideWorkerBridge) return
        val targetLabel = currentSettings?.redactedTarget() ?: "master"
        val view = WorkerStatusMapper.parseStatusJson(OxideWorkerBridge.getWorkerStatus(), targetLabel)
        currentState = view.workerState
        currentMessage = view.detail
        activeTasks = view.activeTasks
        totalExecutedTasks = view.totalTasks

        val notifKey = "${view.notificationTitle}\n${view.notificationDetail}"
        if (notifKey != lastNotificationText) {
            lastNotificationText = notifKey
            notificationManager.updateNotification(view.notificationTitle, view.notificationDetail)
        }
        notifyStateChanged(currentState, currentMessage)
    }

    fun stopWorkerService() {
        statusHandler.removeCallbacks(statusPollRunnable)
        if (!isRunning.get()) return
        isRunning.set(false)
        deviceIdleDispatcher.reset()

        activeEngine?.stop()
        activeEngine = null
        lastNotificationText = ""

        releaseWakeLocks()
        currentState = WorkerState.STOPPED
        currentMessage = "Worker stopped"
        notifyStateChanged(currentState, currentMessage)
        stopForeground(STOP_FOREGROUND_REMOVE)
    }

    // Engine Listener Callbacks
    override fun onStateChanged(state: WorkerState, message: String) {
        currentState = state
        currentMessage = message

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

        val master = currentConfig?.masterAddress ?: ""
        val statusText = "Active | Tasks: $activeTasks | Master: $master"
        val details = "Total Executed: $totalExecuted | Cores: ${currentConfig?.cores ?: 0}"
        notificationManager.updateNotification(statusText, details)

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

    fun isWorkerRunning(): Boolean = isRunning.get()
    fun getCurrentConfig(): WorkerConfig? = currentConfig

    override fun onDestroy() {
        Log.i(TAG, "OxideWorkerService onDestroy")
        stopWorkerService()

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
