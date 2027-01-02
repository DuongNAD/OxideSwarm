package com.oxideswarm.worker

import android.Manifest
import android.content.*
import android.content.pm.PackageManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.widget.*
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import com.google.android.material.button.MaterialButton
import com.google.android.material.switchmaterial.SwitchMaterial
import com.google.android.material.textfield.TextInputEditText
import com.oxideswarm.worker.runner.OxideWorkerBridge
import com.oxideswarm.worker.runner.WorkerConnectionState
import com.oxideswarm.worker.runner.WorkerState
import com.oxideswarm.worker.runner.WorkerStatusMapper
import com.oxideswarm.worker.runner.WorkerStatusView
import com.oxideswarm.worker.service.OxideWorkerService
import com.oxideswarm.worker.settings.SavedWorkerSettings
import com.oxideswarm.worker.settings.WorkerSettings
import com.oxideswarm.worker.util.BatteryOptimizationHelper
import com.oxideswarm.worker.util.SystemInfoHelper

class MainActivity : AppCompatActivity(), OxideWorkerService.WorkerServiceListener {

    private var workerService: OxideWorkerService? = null
    private var isBound = false

    // UI elements
    private lateinit var tvStatusTitle: TextView
    private lateinit var tvStatusDetails: TextView
    private lateinit var tvPidOom: TextView
    private lateinit var viewStatusDot: android.view.View
    private lateinit var btnStart: MaterialButton
    private lateinit var btnStop: MaterialButton
    private lateinit var tvBatteryExemptStatus: TextView
    private lateinit var btnRequestBatteryExemption: MaterialButton
    private lateinit var btnOemGuide: MaterialButton
    private lateinit var btnOpenDashboard: MaterialButton
    private lateinit var btnScanMaster: MaterialButton
    private lateinit var etMasterAddress: TextInputEditText
    private lateinit var etWorkerName: TextInputEditText
    private lateinit var etCores: TextInputEditText
    private lateinit var etRamMb: TextInputEditText
    private lateinit var etClusterSecret: TextInputEditText
    private lateinit var switchSimulateGpu: SwitchMaterial
    private lateinit var switchAutoStart: SwitchMaterial
    private lateinit var tvLogs: TextView
    private lateinit var scrollLogs: ScrollView
    private lateinit var btnClearLogs: TextView
    private lateinit var btnCopyLogs: TextView
    private lateinit var tvEngineBadge: TextView

    private val logBuffer = StringBuilder()
    private var lastDiscoveredWebUi: String? = null
    // True when the last scan found a master whose beacon advertises no dashboard URL: its
    // dashboard listens on the master machine only (the default), so there is nothing to open.
    private var lastDiscoveryHasNoDashboard = false
    private var lastSavedSettings: SavedWorkerSettings? = null
    private val uiStatusHandler = Handler(Looper.getMainLooper())
    private val uiStatusPoller = object : Runnable {
        override fun run() {
            pollLiveBridgeStatus()
            uiStatusHandler.postDelayed(this, UI_STATUS_POLL_MS)
        }
    }

    private val serviceConnection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, service: IBinder?) {
            val binder = service as? OxideWorkerService.LocalBinder
            workerService = binder?.getService()
            isBound = true
            workerService?.registerUiListener(this@MainActivity)
            workerService?.syncDeviceIdleState()
            updateOomDisplay()
        }

        override fun onServiceDisconnected(name: ComponentName?) {
            workerService?.unregisterUiListener(this@MainActivity)
            workerService = null
            isBound = false
            if (OxideWorkerBridge.isAvailable()) {
                runOnUiThread { pollLiveBridgeStatus() }
            } else {
                updateUiState(WorkerState.STOPPED, "Service disconnected")
            }
        }
    }

    private val requestNotificationPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { isGranted ->
            if (!isGranted) {
                appendLog("[WARN] Notification permission denied. Foreground status might not be visible.")
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Keep phone screen awake while OxideSwarm app is open
        window.addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        setContentView(R.layout.activity_main)

        initViews()
        loadPreferences()
        checkPermissions()
        refreshBatteryOptimizationStatus()

        // If no master/ticket is saved yet, attempt UDP beacon auto-scan via native library
        val currentMaster = etMasterAddress.text?.toString()?.trim().orEmpty()
        if (currentMaster.isEmpty() || currentMaster.equals("auto", ignoreCase = true)) {
            scanForMaster(showToast = false)
        }

        // Bind to existing running service if already started
        val serviceIntent = Intent(this, OxideWorkerService::class.java)
        bindService(serviceIntent, serviceConnection, 0)
    }

    private fun initViews() {
        tvStatusTitle = findViewById(R.id.tvStatusTitle)
        tvStatusDetails = findViewById(R.id.tvStatusDetails)
        tvPidOom = findViewById(R.id.tvPidOom)
        viewStatusDot = findViewById(R.id.viewStatusDot)
        btnStart = findViewById(R.id.btnStartWorker)
        btnStop = findViewById(R.id.btnStopWorker)
        tvBatteryExemptStatus = findViewById(R.id.tvBatteryExemptStatus)
        btnRequestBatteryExemption = findViewById(R.id.btnRequestBatteryExemption)
        btnOemGuide = findViewById(R.id.btnOemGuide)
        btnOpenDashboard = findViewById(R.id.btnOpenDashboard)
        btnScanMaster = findViewById(R.id.btnScanMaster)
        etMasterAddress = findViewById(R.id.etMasterAddress)
        etWorkerName = findViewById(R.id.etWorkerName)
        etCores = findViewById(R.id.etCores)
        etRamMb = findViewById(R.id.etRamMb)
        etClusterSecret = findViewById(R.id.etClusterSecret)
        switchSimulateGpu = findViewById(R.id.switchSimulateGpu)
        switchAutoStart = findViewById(R.id.switchAutoStart)
        tvLogs = findViewById(R.id.tvLogs)
        scrollLogs = findViewById(R.id.scrollLogs)
        btnClearLogs = findViewById(R.id.btnClearLogs)
        btnCopyLogs = findViewById(R.id.btnCopyLogs)
        tvEngineBadge = findViewById(R.id.tvEngineBadge)

        tvEngineBadge.text = if (OxideWorkerBridge.isAvailable()) "In-Process JNI" else "Managed Process"

        btnStart.setOnClickListener { handleStartWorker() }
        btnStop.setOnClickListener { handleStopWorker() }
        btnScanMaster.setOnClickListener { scanForMaster(showToast = true) }
        
        btnOpenDashboard.setOnClickListener {
            if (lastDiscoveryHasNoDashboard) {
                Toast.makeText(this, "This master's dashboard listens on the master machine only; start the master with --web-ui-addr to open it from here", Toast.LENGTH_LONG).show()
                return@setOnClickListener
            }
            val targetUrl = lastDiscoveredWebUi ?: run {
                val master = etMasterAddress.text?.toString()?.trim().orEmpty()
                val host = if (master.contains(":")) master.split(":")[0] else master
                if (host.isEmpty() || host.equals("auto", ignoreCase = true) || host.startsWith("{")) {
                    // No address of this owner's network is baked in: ask for one instead of guessing.
                    Toast.makeText(this, "Enter the master address or tap Scan Master first", Toast.LENGTH_SHORT).show()
                    return@setOnClickListener
                }
                "http://$host:8080"
            }
            val intent = Intent(Intent.ACTION_VIEW, android.net.Uri.parse(targetUrl))
            try {
                startActivity(intent)
            } catch (e: Exception) {
                Toast.makeText(this, "Cannot open browser", Toast.LENGTH_SHORT).show()
            }
        }

        btnRequestBatteryExemption.setOnClickListener {
            val intent = BatteryOptimizationHelper.createRequestIgnoreBatteryOptimizationsIntent(this)
            try {
                startActivity(intent)
            } catch (e: Exception) {
                Toast.makeText(this, "Unable to launch battery settings", Toast.LENGTH_SHORT).show()
            }
        }

        btnOemGuide.setOnClickListener {
            val opened = BatteryOptimizationHelper.openOemBackgroundSettings(this)
            if (!opened) {
                Toast.makeText(this, "Could not identify OEM settings; please check battery settings.", Toast.LENGTH_LONG).show()
            }
        }

        btnClearLogs.setOnClickListener {
            logBuffer.clear()
            tvLogs.text = ""
        }

        btnCopyLogs.setOnClickListener {
            val clipboard = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            val clip = ClipData.newPlainText("OxideSwarm Logs", logBuffer.toString())
            clipboard.setPrimaryClip(clip)
            Toast.makeText(this, "Logs copied to clipboard", Toast.LENGTH_SHORT).show()
        }
    }

    private fun loadPreferences() {
        val loaded = WorkerSettings.fromContext(this).load(
            defaultWorkerName = SystemInfoHelper.getDefaultWorkerName(),
            defaultCores = SystemInfoHelper.getAvailableCores(),
            defaultRamMb = SystemInfoHelper.getTotalRamMb(this)
        )
        lastSavedSettings = loaded

        etMasterAddress.setText(loaded.inputFieldValue())
        etWorkerName.setText(loaded.workerName)
        etCores.setText(loaded.cores.toString())
        etRamMb.setText(loaded.ramMb.toString())
        etClusterSecret.setText(loaded.clusterSecret.orEmpty())
        switchSimulateGpu.isChecked = loaded.simulateGpu
        switchAutoStart.isChecked = loaded.autoStartOnBoot
    }

    private fun savePreferences(settings: SavedWorkerSettings) {
        WorkerSettings.fromContext(this).save(settings)
        lastSavedSettings = settings
    }

    private fun checkPermissions() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED) {
                requestNotificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
    }

    private fun refreshBatteryOptimizationStatus() {
        val isExempt = BatteryOptimizationHelper.isIgnoringBatteryOptimizations(this)
        if (isExempt) {
            tvBatteryExemptStatus.text = getString(R.string.battery_exempt_yes)
            tvBatteryExemptStatus.setTextColor(ContextCompat.getColor(this, R.color.status_green))
            btnRequestBatteryExemption.isEnabled = false
            btnRequestBatteryExemption.text = "Exemption Granted"
        } else {
            tvBatteryExemptStatus.text = getString(R.string.battery_exempt_no)
            tvBatteryExemptStatus.setTextColor(ContextCompat.getColor(this, R.color.status_amber))
            btnRequestBatteryExemption.isEnabled = true
            btnRequestBatteryExemption.text = getString(R.string.btn_request_battery_exemption)
        }
    }

    private fun handleStartWorker() {
        val master = etMasterAddress.text?.toString()?.trim().orEmpty()
        val name = etWorkerName.text?.toString()?.trim().orEmpty()
        val cores = etCores.text?.toString()?.toIntOrNull() ?: SystemInfoHelper.getAvailableCores()
        val ramMb = etRamMb.text?.toString()?.toLongOrNull() ?: SystemInfoHelper.getTotalRamMb(this)
        val simulateGpu = switchSimulateGpu.isChecked
        val autoStart = switchAutoStart.isChecked
        val secret = etClusterSecret.text?.toString()?.trim().orEmpty()

        val settings = WorkerSettings.fromUserInput(
            masterOrTicket = master,
            workerName = name,
            defaultWorkerName = SystemInfoHelper.getDefaultWorkerName(),
            cores = cores,
            ramMb = ramMb,
            simulateGpu = simulateGpu,
            autoStartOnBoot = autoStart,
            clusterSecret = secret
        )
        if (!settings.hasTarget()) {
            etMasterAddress.error = "Master address or P2P ticket required (cluster port, e.g. 192.168.1.100:8088 - not the dashboard port 8080 - or {\"id\":...})"
            return
        }

        savePreferences(settings)

        appendLog("[UI] Requesting Worker Service Start -> ${settings.redactedTarget()}...")
        OxideWorkerService.startService(this)

        val serviceIntent = Intent(this, OxideWorkerService::class.java)
        bindService(serviceIntent, serviceConnection, Context.BIND_AUTO_CREATE)
    }

    private fun handleStopWorker() {
        appendLog("[UI] Stopping Worker Service...")
        workerService?.stopWorkerService()
        if (isBound) {
            workerService?.unregisterUiListener(this)
            unbindService(serviceConnection)
            isBound = false
        }
        OxideWorkerService.stopService(this)
        if (OxideWorkerBridge.isAvailable()) {
            pollLiveBridgeStatus()
        } else {
            updateUiState(WorkerState.STOPPED, "Worker stopped by user")
        }
    }

    private fun scanForMaster(showToast: Boolean = false) {
        if (showToast) {
            Toast.makeText(this, "Scanning LAN for Master via UDP discovery...", Toast.LENGTH_SHORT).show()
        }
        appendLog("[DISCOVERY] Probing LAN via nativeDiscoverMaster...")

        Thread {
            var discoveredMasterCluster: String? = null
            var discoveredHostName: String? = null
            var discoveredWebUi: String? = null

            // AND-2: use native UDP beacon discovery only (no cleartext HTTP :8080 probe).
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            val multicastLock = wm?.createMulticastLock("OxideSwarm::MainScanMulticastLock")?.apply {
                setReferenceCounted(false)
            }
            try {
                multicastLock?.acquire()
                if (OxideWorkerBridge.isAvailable()) {
                    try {
                        val jsonStr = OxideWorkerBridge.discoverMaster(1800)
                        val json = org.json.JSONObject(jsonStr)
                        if (json.optBoolean("found", false)) {
                            discoveredMasterCluster = json.optString("cluster_addr").takeIf { it.isNotBlank() }
                            discoveredHostName = json.optString("hostname").takeIf { it.isNotBlank() }
                            discoveredWebUi = if (json.isNull("web_ui_url")) "" else json.optString("web_ui_url", "")
                        }
                    } catch (e: Exception) {
                        android.util.Log.w("MainActivity", "JNI discovery exception", e)
                    }
                }
            } finally {
                try {
                    if (multicastLock?.isHeld == true) multicastLock.release()
                } catch (_: Exception) {}
            }

            runOnUiThread {
                if (discoveredMasterCluster != null) {
                    val advertisedWebUi = discoveredWebUi
                    lastDiscoveredWebUi = advertisedWebUi?.takeIf { it.isNotBlank() }
                    lastDiscoveryHasNoDashboard = advertisedWebUi != null && advertisedWebUi.isBlank()
                    etMasterAddress.setText(discoveredMasterCluster)
                    val hostDisplay = discoveredHostName ?: "OxideMaster"
                    appendLog("[DISCOVERY] Found Master: $hostDisplay ($discoveredMasterCluster)")
                    tvStatusDetails.text = "Master: $hostDisplay ($discoveredMasterCluster)"
                    btnOpenDashboard.text = "Open Dashboard ($hostDisplay)"
                    Toast.makeText(this, "Found Master: $hostDisplay ($discoveredMasterCluster)", Toast.LENGTH_LONG).show()
                } else {
                    appendLog("[DISCOVERY] No Master beacon received on LAN.")
                    if (showToast) {
                        Toast.makeText(this, "No Master found on LAN", Toast.LENGTH_SHORT).show()
                    }
                }
            }
        }.start()
    }

    private fun updateOomDisplay() {
        val pid = SystemInfoHelper.getCurrentPid()
        val oom = SystemInfoHelper.readCurrentOomScoreAdj()
        tvPidOom.text = "PID: $pid | oom_adj: $oom"
    }

    private fun updateUiState(state: WorkerState, message: String) {
        runOnUiThread {
            when (state) {
                WorkerState.RUNNING -> {
                    tvStatusTitle.text = getString(R.string.status_running)
                    tvStatusTitle.setTextColor(ContextCompat.getColor(this, R.color.status_green))
                    viewStatusDot.backgroundTintList = ContextCompat.getColorStateList(this, R.color.status_green)
                    btnStart.isEnabled = false
                    btnStop.isEnabled = true
                }
                WorkerState.STARTING -> {
                    tvStatusTitle.text = getString(R.string.status_connecting)
                    tvStatusTitle.setTextColor(ContextCompat.getColor(this, R.color.status_amber))
                    viewStatusDot.backgroundTintList = ContextCompat.getColorStateList(this, R.color.status_amber)
                    btnStart.isEnabled = false
                    btnStop.isEnabled = true
                }
                WorkerState.STOPPED -> {
                    tvStatusTitle.text = getString(R.string.status_stopped)
                    tvStatusTitle.setTextColor(ContextCompat.getColor(this, R.color.status_red))
                    viewStatusDot.backgroundTintList = ContextCompat.getColorStateList(this, R.color.status_red)
                    btnStart.isEnabled = true
                    btnStop.isEnabled = false
                }
                WorkerState.ERROR -> {
                    tvStatusTitle.text = "ERROR"
                    tvStatusTitle.setTextColor(ContextCompat.getColor(this, R.color.status_red))
                    viewStatusDot.backgroundTintList = ContextCompat.getColorStateList(this, R.color.status_red)
                    btnStart.isEnabled = true
                    btnStop.isEnabled = false
                }
            }
            tvStatusDetails.text = message
            updateOomDisplay()
        }
    }

    override fun onStatusChanged(state: WorkerState, message: String, activeTasks: Int, totalTasks: Int) {
        // When the in-process JNI library is available, applyStatusView (backed by
        // nativeGetWorkerStatus) is the sole writer of the status title, detail, and Start/Stop
        // buttons so the screen never flickers between ERROR and LOST.
        if (OxideWorkerBridge.isAvailable()) {
            runOnUiThread { pollLiveBridgeStatus() }
            return
        }
        val details = if (state == WorkerState.RUNNING) {
            "Connected | Tasks Active: $activeTasks | Total Executed: $totalTasks"
        } else {
            message
        }
        updateUiState(state, details)
    }

    override fun onLogReceived(line: String) {
        runOnUiThread {
            appendLog(line)
        }
    }

    private fun appendLog(line: String) {
        if (logBuffer.length > 50000) {
            logBuffer.delete(0, 10000)
        }
        logBuffer.append(line).append("\n")
        tvLogs.text = logBuffer.toString()
        scrollLogs.post { scrollLogs.fullScroll(ScrollView.FOCUS_DOWN) }
    }

    private fun pollLiveBridgeStatus() {
        if (!OxideWorkerBridge.isAvailable()) return
        val targetLabel = lastSavedSettings?.redactedTarget() ?: "master"
        val view = WorkerStatusMapper.parseStatusJson(OxideWorkerBridge.getWorkerStatus(), targetLabel)
        applyStatusView(view)
    }

    private fun applyStatusView(view: WorkerStatusView) {
        val (colorRes, canStart, canStop) = when (view.connectionState) {
            WorkerConnectionState.CONNECTED -> Triple(R.color.status_green, false, true)
            WorkerConnectionState.STARTING -> Triple(R.color.status_amber, false, true)
            WorkerConnectionState.SLEEPING -> Triple(R.color.status_amber, false, true)
            WorkerConnectionState.LOST -> Triple(R.color.status_amber, false, true)
            WorkerConnectionState.REFUSED -> Triple(R.color.status_red, !OxideWorkerBridge.isRunning(), OxideWorkerBridge.isRunning())
            WorkerConnectionState.STOPPED -> Triple(R.color.status_red, true, false)
        }
        tvStatusTitle.text = view.statusLabel
        tvStatusTitle.setTextColor(ContextCompat.getColor(this, colorRes))
        viewStatusDot.backgroundTintList = ContextCompat.getColorStateList(this, colorRes)
        btnStart.isEnabled = canStart
        btnStop.isEnabled = canStop
        tvStatusDetails.text = view.detail
        updateOomDisplay()
    }

    override fun onResume() {
        super.onResume()
        refreshBatteryOptimizationStatus()
        workerService?.syncDeviceIdleState()
        updateOomDisplay()
        pollLiveBridgeStatus()
        uiStatusHandler.removeCallbacks(uiStatusPoller)
        uiStatusHandler.postDelayed(uiStatusPoller, UI_STATUS_POLL_MS)
    }

    override fun onPause() {
        uiStatusHandler.removeCallbacks(uiStatusPoller)
        super.onPause()
    }

    override fun onDestroy() {
        uiStatusHandler.removeCallbacks(uiStatusPoller)
        if (isBound) {
            workerService?.unregisterUiListener(this)
            unbindService(serviceConnection)
            isBound = false
        }
        super.onDestroy()
    }

    companion object {
        private const val UI_STATUS_POLL_MS = 1000L
    }
}
