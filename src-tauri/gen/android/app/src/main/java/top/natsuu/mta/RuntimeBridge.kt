package top.natsuu.mta

import android.app.AlarmManager
import android.content.ClipData
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.ActivityNotFoundException
import android.app.ActivityManager
import android.app.Activity
import android.content.pm.ActivityInfo
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.PowerManager
import android.os.ParcelFileDescriptor
import android.os.Looper
import android.os.Process
import android.os.SystemClock
import android.provider.MediaStore
import android.provider.Settings
import android.util.Log
import android.view.WindowManager
import android.widget.Toast
import androidx.core.view.WindowInsetsCompat
import java.io.File
import java.io.IOException
import java.time.format.DateTimeFormatter
import java.util.Locale
import java.util.concurrent.Callable
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.lang.ref.WeakReference
import kotlin.concurrent.thread
import org.json.JSONArray
import org.json.JSONObject
import androidx.core.content.FileProvider
import top.natsuu.mta.pip.PreviewRouter
import top.natsuu.mta.overlay.RunOverlayController
import top.natsuu.mta.control.ControlHost
import top.natsuu.mta.control.ControlServiceClient
import top.natsuu.mta.control.PrivilegedBackends
import top.natsuu.mta.control.ThreadDump

object RuntimeBridge {
    init {
        System.loadLibrary("maa_tauri_android_lib")
    }

    private const val RESTART_FALLBACK_KILL_MS = 3_000L
    private const val APP_EXIT_SETTLE_MS = 500L
    private const val APP_EXIT_WAKE_TIMEOUT_MS = 5_000L
    private const val CONFIGURATION_PICK_TIMEOUT_MS = 120_000L
    private const val MAX_IMAGE_BYTES = 16L * 1024L * 1024L
    private const val START_VIRTUAL_DISPLAY_TIMEOUT_MS = 30_000L
    private const val VIRTUAL_DISPLAY_CALL_TIMEOUT_MS = 15_000L
    private const val CONTROL_DIAGNOSTIC_TIMEOUT_MS = 3_000L

    @Volatile
    private var agentContext: Context? = null

    private val mainHandler = Handler(Looper.getMainLooper())
    private val controlCallExecutor = Executors.newCachedThreadPool { runnable ->
        Thread(runnable, "mta-control-call").apply { isDaemon = true }
    }

    @Volatile
    private var controlClient: ControlServiceClient? = null
    private var hostActivity: WeakReference<Activity>? = null
    @Volatile
    private var debugMode = false
    @Volatile
    private var lastControlCallFailure: String? = null
    @Volatile
    private var physicalScreenWidth = 0
    @Volatile
    private var physicalScreenHeight = 0
    private var wakeLock: PowerManager.WakeLock? = null

    private class ConfigurationPickRequest {
        val path = AtomicReference<String?>(null)
        val error = AtomicReference<String?>(null)
        val latch = CountDownLatch(1)
    }

    private val configurationPickRequest = AtomicReference<ConfigurationPickRequest?>(null)
    private val imagePickRequest = AtomicReference<ConfigurationPickRequest?>(null)

    @Volatile
    private var configurationFilePickerLauncher: ((Array<String>) -> Unit)? = null
    @Volatile
    private var imageFilePickerLauncher: ((Array<String>) -> Unit)? = null

    private const val LOG_TAG = "MaaTauriAndroidControl"

    @JvmStatic
    fun setDebugMode(enabled: Boolean) {
        debugMode = enabled
    }

    @JvmStatic
    fun logDebug(message: String) {
        if (debugMode) Log.d(LOG_TAG, message)
    }

    @JvmStatic
    fun releaseStartupSplash() {
        StartupSplashGate.release()
    }

    @JvmStatic
    fun attachContext(context: Context) {
        agentContext = context.applicationContext
        setPrivilegedBackend(PrivilegedBackends.readSelection(context))
        physicalScreenWidth = context.resources.displayMetrics.widthPixels
        physicalScreenHeight = context.resources.displayMetrics.heightPixels
    }

    @JvmStatic
    fun agentBridgeContext(): Any? = agentContext

    @JvmStatic
    fun attachActivity(activity: Activity) {
        hostActivity = WeakReference(activity)
        mainHandler.post {
            if (hostActivity?.get() !== activity) return@post
            (activity as? MainActivity)?.pipController?.apply {
                setRunActive(pipRunActive)
                val display = pipDisplay
                if (display != null) displayStarted(display[0], display[1], display[2])
            }
        }
    }

    @JvmStatic
    fun detachActivity(activity: Activity) {
        if (hostActivity?.get() !== activity) return
        hostActivity = null
    }

    @JvmStatic
    fun registerConfigurationFilePicker(launcher: (Array<String>) -> Unit) {
        configurationFilePickerLauncher = launcher
    }

    @JvmStatic
    fun registerImageFilePicker(launcher: (Array<String>) -> Unit) {
        imageFilePickerLauncher = launcher
    }

    @JvmStatic
    fun pickOptionFile(): String? = OptionPathPicker.pick(directory = false)

    @JvmStatic
    fun pickOptionDirectory(): String? = OptionPathPicker.pick(directory = true)

    @JvmStatic
    fun pickConfigurationFile(): String? {
        if (agentContext == null) return JSONObject().put("error", "readFailed").toString()
        val request = ConfigurationPickRequest()
        if (!configurationPickRequest.compareAndSet(null, request)) {
            // Only one Rust picker can be waiting, and a stale system dialog is
            // resolved by its own callback or timeout before the next import.
            return JSONObject().put("error", "readFailed").toString()
        }
        mainHandler.post {
            val launcher = configurationFilePickerLauncher
            if (launcher == null) {
                request.error.set("readFailed")
                completeConfigurationFilePick(null)
            } else {
                runCatching {
                    launcher(arrayOf("application/json"))
                }.onFailure { error ->
                    request.error.set("readFailed")
                    Log.w(LOG_TAG, "Could not open the configuration picker", error)
                    completeConfigurationFilePick(null)
                }
            }
        }
        val completed = request.latch.await(
            CONFIGURATION_PICK_TIMEOUT_MS,
            TimeUnit.MILLISECONDS,
        )
        if (!completed) {
            configurationPickRequest.compareAndSet(request, null)
            request.error.set("readFailed")
        }
        val error = request.error.get()
        if (error != null) return JSONObject().put("error", error).toString()
        return request.path.get()?.let { JSONObject().put("path", it).toString() }
    }

    @JvmStatic
    fun pickImageFile(): String? {
        if (agentContext == null) return null
        val request = ConfigurationPickRequest()
        if (imagePickRequest.getAndSet(request) != null) {
            // Each import owns a separate request, while the UI prevents two
            // background operations from overlapping.
            return null
        }
        mainHandler.post {
            val launcher = imageFilePickerLauncher
            if (launcher == null) {
                completeImageFilePick(null)
            } else {
                runCatching {
                    launcher(arrayOf("image/*"))
                }.onFailure { error ->
                    Log.w(LOG_TAG, "Could not open the image picker", error)
                    completeImageFilePick(null)
                }
            }
        }
        val completed = request.latch.await(
            CONFIGURATION_PICK_TIMEOUT_MS,
            TimeUnit.MILLISECONDS,
        )
        if (!completed) {
            imagePickRequest.compareAndSet(request, null)
        }
        return request.path.get()
    }

    @JvmStatic
    fun completeConfigurationFilePick(uri: Uri?) {
        val request = configurationPickRequest.getAndSet(null)
        if (request == null || uri == null) {
            request?.latch?.countDown()
            return
        }
        thread(name = "mta-copy-configuration-import") {
            val path = runCatching {
                val context = requireNotNull(agentContext) {
                    "the app context is unavailable"
                }
                val importDir = File(context.cacheDir, "configuration-imports")
                importDir.mkdirs()
                val target = File.createTempFile("configuration-", ".json", importDir)
                try {
                    context.contentResolver.openInputStream(uri)?.use { input ->
                        target.outputStream().use { output ->
                            ConfigurationImportCopy.copy(input, output)
                        }
                    } ?: throw IOException("could not open the selected configuration")
                    target.absolutePath
                } catch (error: Throwable) {
                    target.delete()
                    throw error
                }
            }.onFailure { error ->
                request.error.set(if (error is ConfigurationImportTooLarge) "tooLarge" else "readFailed")
                Log.w(LOG_TAG, "Could not copy the selected configuration", error)
            }.getOrNull()
            request.path.set(path)
            request.latch.countDown()
        }
    }

    @JvmStatic
    fun completeImageFilePick(uri: Uri?) {
        val request = imagePickRequest.getAndSet(null)
        if (request == null || uri == null) {
            request?.latch?.countDown()
            return
        }
        thread(name = "mta-copy-background-image") {
            val path = runCatching {
                val context = requireNotNull(agentContext) {
                    "the app context is unavailable"
                }
                val importDir = File(context.cacheDir, "background-imports")
                importDir.mkdirs()
                val target = File.createTempFile("background-", ".image", importDir)
                try {
                    context.contentResolver.openInputStream(uri)?.use { input ->
                        target.outputStream().use { output ->
                            val buffer = ByteArray(64 * 1024)
                            var total = 0L
                            while (true) {
                                val count = input.read(buffer)
                                if (count < 0) break
                                total += count
                                if (total > MAX_IMAGE_BYTES) {
                                    throw IOException("background image is too large")
                                }
                                output.write(buffer, 0, count)
                            }
                        }
                    } ?: throw IOException("could not open the selected image")
                    target.absolutePath
                } catch (error: Throwable) {
                    target.delete()
                    throw error
                }
            }.onFailure { error ->
                Log.w(LOG_TAG, "Could not copy the selected image", error)
            }.getOrNull()
            request.path.set(path)
            request.latch.countDown()
        }
    }

    /**
     * Restarts the whole app process through a short-lived `:restart` activity.
     * That process kills this process, then launches a clean main task; the old
     * direct or AlarmManager relaunch could hit onNewIntent or depend on an
     * exact-alarm grant. The caller must persist settings first. A fallback
     * kill prevents the main process from lingering if the relay cannot start.
     */
    @JvmStatic
    fun restartApp(): Boolean {
        val context = agentContext ?: return false
        val relay = Intent(context, RestartActivity::class.java)
            .putExtra(RestartActivity.EXTRA_MAIN_PID, Process.myPid())
        runCatching { context.startActivity(relay) }.getOrElse { error ->
            Log.w(LOG_TAG, "Could not start the restart relay", error)
            return false
        }
        mainHandler.postDelayed(
            { Process.killProcess(Process.myPid()) },
            RESTART_FALLBACK_KILL_MS,
        )
        return true
    }

    /**
     * Ends the app process after a run has reached a natural terminal state.
     * Rust has already flushed telemetry; this gives posted UI/service work a
     * short grace period, then Java exit invokes the process shutdown hooks.
     * The privileged service observes owner-binder death and cleans up its
     * virtual display, target apps and shell process.
     */
    @JvmStatic
    fun exitApp(): Boolean {
        val context = agentContext ?: return false
        val powerManager =
            context.getSystemService(Context.POWER_SERVICE) as? PowerManager
        val wakeLock = powerManager?.newWakeLock(
            PowerManager.PARTIAL_WAKE_LOCK,
            "mta:appExitAfterRun",
        )
        wakeLock?.setReferenceCounted(false)
        runCatching { wakeLock?.acquire(APP_EXIT_WAKE_TIMEOUT_MS) }
        mainHandler.post { runCatching { RunOverlayController.hidePanelForStart() } }
        thread(name = "mta-app-exit") {
            try {
                Thread.sleep(APP_EXIT_SETTLE_MS)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
            Runtime.getRuntime().exit(0)
        }
        return true
    }

    @JvmStatic
    fun setVirtualDisplayLandscape(enabled: Boolean): Boolean {
        val activity = hostActivity?.get() ?: return false
        val targetOrientation = if (enabled) {
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        } else {
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
        }
        logDebug(
            "Virtual display orientation requested: enabled=$enabled, " +
                "current=${activity.requestedOrientation}, target=$targetOrientation",
        )
        return runCatching {
            if (Looper.myLooper() == Looper.getMainLooper()) {
                activity.requestedOrientation = targetOrientation
            } else {
                mainHandler.post {
                    activity.requestedOrientation = targetOrientation
                    logDebug(
                        "Virtual display orientation posted: enabled=$enabled",
                    )
                }
            }
            true
        }.getOrDefault(false)
    }

    @JvmStatic
    fun isVirtualDisplayPortrait(): Boolean =
        BuildConfig.VIRTUAL_DISPLAY_ORIENTATION == "portrait"

    // These visibility flags and all wake-lock mutations are owned by the main handler.
    private var displayActivityResumed = false
    private var displayPreviewVisible = false
    private var displayPipVisible = false

    fun setDisplayActivityResumed(resumed: Boolean) {
        mainHandler.post { displayActivityResumed = resumed; refreshDisplayWakeLock() }
    }

    fun setDisplayPipVisible(visible: Boolean) {
        mainHandler.post { displayPipVisible = visible; refreshDisplayWakeLock() }
    }

    private fun refreshDisplayWakeLock() {
        if (shouldKeepDisplayAwake(pipDisplay != null, pipRunActive, displayActivityResumed,
                displayPreviewVisible, displayPipVisible)) {
            if (wakeLock?.isHeld != true) acquireVirtualDisplayWakeLock()
        } else releaseVirtualDisplayWakeLock()
    }

    @Volatile private var pipRunActive = false
    @Volatile private var pipDisplay: IntArray? = null

    @JvmStatic
    fun updateVirtualDisplayPip(json: String): Boolean {
        val activity = hostActivity?.get() as? MainActivity ?: return false
        // Reject malformed calls before accepting their asynchronous UI work.
        runCatching { JSONObject(json).getBoolean("eligible") }.getOrElse { return false }
        val observedDisplay = pipDisplay
        val request = JSONObject(json)
        mainHandler.post {
            if (hostActivity?.get() === activity) {
                if (pipDisplay === observedDisplay && request.optInt("displayId", -1) == observedDisplay?.get(0)) {
                    displayPreviewVisible = request.optBoolean("viewing", false)
                    refreshDisplayWakeLock()
                }
                runCatching { activity.pipController.update(json) }
                    .onFailure { Log.w(LOG_TAG, "Could not update PiP request", it) }
            }
        }
        return true
    }

    @JvmStatic
    fun runServiceDestroyed() { setPipRunActive(false) }

    @JvmStatic
    fun setPipRunActive(active: Boolean): Boolean {
        pipRunActive = active
        mainHandler.post {
            refreshDisplayWakeLock()
            (hostActivity?.get() as? MainActivity)?.pipController?.setRunActive(active)
        }
        return true
    }

    @JvmStatic
    fun invalidatePipDisplay(expectedDisplayId: Int? = null) {
        if (expectedDisplayId != null && pipDisplay?.get(0) != expectedDisplayId) return
        pipDisplay = null
        PreviewRouter.stop()
        mainHandler.post {
            if (pipDisplay == null) {
                displayPreviewVisible = false
                displayPipVisible = false
                refreshDisplayWakeLock()
                (hostActivity?.get() as? MainActivity)?.pipController?.displayStopped()
            }
        }
    }

    @JvmStatic
    fun startRunForegroundService(): Boolean {
        val context = agentContext ?: return false
        val accepted = RunForegroundService.start(context)
        setPipRunActive(accepted)
        return accepted
    }

    @JvmStatic
    fun stopRunForegroundService(): Boolean {
        val context = agentContext ?: return false
        setPipRunActive(false)
        RunForegroundService.stop(context)
        return true
    }

    /** Rust 侧每个任务开始时推送的一帧进度（JSON，见 run_progress.rs 的 payload 约定） */
    @JvmStatic
    fun updateRunProgress(json: String): Boolean {
        val context = agentContext ?: return false
        return RunForegroundService.updateProgress(context, json)
    }

    /** focus 内容首行作为状态句合并进当前进度快照 */
    @JvmStatic
    fun updateRunFocusStatus(status: String): Boolean {
        val context = agentContext ?: return false
        return RunForegroundService.updateStatus(context, status)
    }

    /** 前台悬浮遥控层的一帧运行态（JSON，见 run_progress.rs 的 overlay 约定） */
    @JvmStatic
    fun updateRunOverlay(json: String): Boolean {
        val context = agentContext ?: return false
        return RunOverlayController.update(context, json)
    }

    /**
     * 前台开跑前把展开的悬浮面板收掉并等它退出合成，免得被 core 的首帧截进去。
     * 悬浮球保留（前台运行时唯一的控制入口）。由 Rust 启动链路调用，它按顺序
     * 起任务，这里最多阻塞一次 settle 窗口。
     */
    @JvmStatic
    fun clearRunOverlayForStart(): Boolean {
        val hiddenAt = AtomicLong(0L)
        val latch = CountDownLatch(1)
        mainHandler.post {
            hiddenAt.set(RunOverlayController.hidePanelForStart())
            latch.countDown()
        }
        if (!latch.await(1, TimeUnit.SECONDS)) return true
        val since = hiddenAt.get()
        if (since > 0L) {
            val remaining =
                RunOverlayController.PANEL_CLEAR_SETTLE_MS - (SystemClock.uptimeMillis() - since)
            if (remaining > 0L) SystemClock.sleep(remaining)
        }
        return true
    }

    /** 设置页用它显示悬浮窗权限状态；没权限时这一层画不出来。 */
    @JvmStatic
    fun hasOverlayPermission(): Boolean {
        val context = agentContext ?: return false
        return RunOverlayController.hasPermission(context)
    }

    /** 定时页健康卡用：精确闹钟是否还能排（API 31 起系统可在闲置后收回）。 */
    @JvmStatic
    fun canScheduleExactAlarmsNow(): Boolean {
        val context = agentContext ?: return true
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        return context.getSystemService(AlarmManager::class.java)?.canScheduleExactAlarms() == true
    }

    /** 定时页健康卡用：是否已忽略电池优化；没忽略时后台触发可能被延迟或拦截。 */
    @JvmStatic
    fun isBatteryOptimizationIgnored(): Boolean {
        val context = agentContext ?: return false
        return runCatching {
            val pm = context.getSystemService(Context.POWER_SERVICE) as PowerManager
            pm.isIgnoringBatteryOptimizations(context.packageName)
        }.getOrDefault(false)
    }

    /** 定时页健康卡用：通知权限是否已授予（API 33+ 需要 POST_NOTIFICATIONS）。 */
    @JvmStatic
    fun scheduleNotificationsAllowed(): Boolean {
        val context = agentContext ?: return false
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return true
        return context.checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) ==
            android.content.pm.PackageManager.PERMISSION_GRANTED
    }

    /**
     * 定时页自启动引导用：OEM 设置页可用时返回 "oem:<id>"；已知受限厂商找不到
     * 私有设置页时返回 "appDetails"；其它厂商不引导。
     */
    @JvmStatic
    fun autostartGuideTarget(): String? {
        val context = agentContext ?: return null
        return when (val target = AutoStartSettings.resolveTarget(context)) {
            is AutoStartTarget.Oem -> "oem:${target.id}"
            AutoStartTarget.AppDetails -> "appDetails"
            null -> null
        }
    }

    @JvmStatic
    fun openAutostartSettings(): Boolean {
        val context = agentContext ?: return false
        val target = AutoStartSettings.resolveTarget(context) ?: return false
        return runCatching {
            AutoStartSettings.open(context, target)
        }.onFailure { error ->
            Log.w(LOG_TAG, "Could not open the auto-start settings", error)
        }.isSuccess
    }

    /** 打开电池优化设置页，让用户把应用加入白名单。 */
    @JvmStatic
    fun requestBatteryOptimizationExemption(): Boolean {
        return launchSettingsIntent(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
    }

    /** 打开精确闹钟授权页（API 31+）。 */
    @JvmStatic
    fun requestExactAlarmPermission(): Boolean {
        val context = agentContext ?: return true
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        return launchSettingsIntent(
            Intent(
                Settings.ACTION_REQUEST_SCHEDULE_EXACT_ALARM,
                Uri.parse("package:${context.packageName}"),
            ),
        )
    }

    private fun launchSettingsIntent(intent: Intent): Boolean {
        val context = agentContext ?: return false
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        return runCatching { context.startActivity(intent) }
            .onFailure { Log.w(LOG_TAG, "Could not open the settings screen", it) }
            .isSuccess
    }

    /**
     * 打开系统的「显示在其他应用上层」页面。优先用 Activity 启动，拿不到
     * Activity（比如定时轮到点跑起来时）才退回带 NEW_TASK 的应用 context；
     * 用户返回后由设置页重新查询权限。
     */
    @JvmStatic
    fun requestOverlayPermission(): Boolean {
        val context = agentContext ?: return false
        val activity = hostActivity?.get()
        return runCatching {
            mainHandler.post { launchOverlayPermissionSettings(context, activity) }
            true
        }.getOrDefault(false)
    }

    private fun launchOverlayPermissionSettings(context: Context, activity: Activity?) {
        val intent = Intent(
            Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
            Uri.parse("package:${context.packageName}"),
        )
        val started = activity
            ?.let { host -> runCatching { host.startActivity(intent) }.isSuccess }
            ?: false
        if (started) return
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        runCatching { context.startActivity(intent) }
            .onFailure { Log.w(LOG_TAG, "Could not open the overlay permission settings", it) }
    }

    /**
     * Best-effort runtime prompt for POST_NOTIFICATIONS on API 33+. The FGS
     * starts without the permission (the notification just stays hidden), so
     * this fires and forgets; once granted, the next throttled notify shows up.
     */
    @JvmStatic
    fun ensureNotificationPermission(): Boolean {
        val context = agentContext ?: return false
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return true
        val granted = context.checkSelfPermission(
            android.Manifest.permission.POST_NOTIFICATIONS,
        ) == android.content.pm.PackageManager.PERMISSION_GRANTED
        if (granted) return true
        val activity = hostActivity?.get() ?: return false
        return runCatching {
            mainHandler.post {
                activity.requestPermissions(
                    arrayOf(android.Manifest.permission.POST_NOTIFICATIONS),
                    NOTIFICATION_PERMISSION_REQUEST,
                )
            }
            true
        }.getOrDefault(false)
    }

    @JvmStatic
    fun syncScheduleAlarms(): Boolean {
        val context = agentContext ?: return false
        return runCatching {
            ScheduleAlarmManager.sync(context)
        }.onFailure { error ->
            android.util.Log.e("MaaTauriAndroidControl", "Schedule alarm sync failed", error)
        }.getOrDefault(false)
    }

    /**
     * Force-stops the target apps the privileged service recorded while
     * launching onto the controlled display. Called once when a run ends
     * naturally.
     */
    @JvmStatic
    fun stopTargetApp(): Boolean {
        return runCatching {
            ControlHost.current()?.stopTargetApp() ?: false
        }.onFailure { error ->
            android.util.Log.w(
                "MaaTauriAndroidControl",
                "Could not stop the target app after the run",
                error,
            )
        }.getOrDefault(false)
    }

    @JvmStatic
    fun attachControlClient(client: ControlServiceClient) {
        controlClient = client
    }

    @JvmStatic
    fun takeControlCallFailure(): String? {
        val failure = lastControlCallFailure
        lastControlCallFailure = null
        return failure
    }

    /** Queues another preparation attempt; returns a machine-readable result for Rust. */
    @JvmStatic
    fun retryPreparation(): String {
        return AppPreparationManager.retry()
    }

    @JvmStatic
    fun ensureNcnnOpenMpPinned(): Boolean = AppPreparationManager.ensureNcnnOpenMpPinned()

    @JvmStatic
    external fun nativePinNcnnOpenMp(): Boolean

    @JvmStatic
    fun detachControlClient(client: ControlServiceClient) {
        if (controlClient === client) {
            controlClient = null
        }
    }

    @JvmStatic
    fun connectPrivilegedService(timeoutMs: Long): Boolean {
        val client = controlClient ?: return false
        val latch = CountDownLatch(1)
        val connected = AtomicBoolean(false)
        mainHandler.post {
            client.connect { result ->
                connected.set(result)
                latch.countDown()
            }
        }
        return latch.await(timeoutMs, TimeUnit.MILLISECONDS) && connected.get()
    }

    @JvmStatic
    fun requestPrivilegedAccess(): Boolean {
        val client = controlClient ?: return false
        val latch = CountDownLatch(1)
        val granted = AtomicBoolean(false)
        mainHandler.post {
            client.requestPrivilegedAccess { result ->
                granted.set(result)
                latch.countDown()
            }
        }
        return latch.await(60, TimeUnit.SECONDS) && granted.get()
    }

    @JvmStatic
    fun getSelectedPrivilegedBackend(): String {
        return controlClient?.getSelectedPrivilegedBackend()
            ?: agentContext?.let { PrivilegedBackends.readSelection(it) }
            ?: PrivilegedBackends.packaged.resolve(null)
    }

    @JvmStatic
    fun getEnabledPrivilegedBackends(): String =
        JSONArray(PrivilegedBackends.packaged.enabled).toString()

    @JvmStatic
    fun switchPrivilegedBackend(backend: String): Boolean {
        val client = controlClient ?: return false
        val latch = CountDownLatch(1)
        val connected = AtomicBoolean(false)
        thread(name = "mta-switch-privileged-backend") {
            val result = client.switchPrivilegedBackend(backend)
            connected.set(result)
            latch.countDown()
        }
        return latch.await(20, TimeUnit.SECONDS) && connected.get()
    }

    @JvmStatic
    fun openShizuku(): Boolean {
        if (ControlServiceClient.BACKEND_SHIZUKU !in PrivilegedBackends.packaged.enabled) return false
        val context = agentContext ?: return false
        context.packageManager.getLaunchIntentForPackage(SHIZUKU_PACKAGE)?.let { intent ->
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            if (runCatching { context.startActivity(intent) }.isSuccess) return true
        }
        return installBundledShizuku(context)
    }

    private fun installBundledShizuku(context: Context): Boolean {
        return runCatching {
            val apk = File(context.cacheDir, SHIZUKU_BUNDLED_FILE)
            context.assets.open(SHIZUKU_BUNDLED_FILE).use { input ->
                apk.outputStream().use(input::copyTo)
            }
            val uri = FileProvider.getUriForFile(
                context,
                "${context.packageName}.fileprovider",
                apk,
            )
            context.startActivity(
                Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, APK_MIME_TYPE)
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                },
            )
            true
        }.onFailure { error ->
            Log.w(LOG_TAG, "Could not launch the bundled Shizuku installer", error)
        }.getOrDefault(false)
    }

    /**
     * Hands a downloaded APK to the system package installer through
     * FileProvider. Only installs files that live inside this app's cache
     * directory, mirroring where the Rust downloader stores updates, and stops
     * once the installer is launched: whether the install succeeds is decided
     * by the system UI and the user. Returns a machine-readable code for the
     * Rust side: "ok", "noContext", "fileInvalid", "installerNotFound", or
     * "internal".
     */
    @JvmStatic
    fun installUpdateApk(path: String): String {
        val context = agentContext ?: return "noContext"
        val file = runCatching { File(path).canonicalFile }.getOrNull()
        if (file == null || !isInstallableApk(context, file)) return "fileInvalid"
        return try {
            val uri = FileProvider.getUriForFile(
                context,
                "${context.packageName}.fileprovider",
                file,
            )
            val intent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, APK_MIME_TYPE)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            context.startActivity(intent)
            "ok"
        } catch (error: ActivityNotFoundException) {
            android.util.Log.w("MaaTauriAndroidControl", "No activity can install the APK", error)
            "installerNotFound"
        } catch (error: Exception) {
            android.util.Log.w("MaaTauriAndroidControl", "Could not launch the APK installer", error)
            "internal"
        }
    }

    private fun isInstallableApk(context: Context, file: File): Boolean {
        if (!file.name.endsWith(".apk", ignoreCase = true)) return false
        if (!file.isFile || file.length() <= 0L) return false
        val cacheRoot = runCatching { context.cacheDir.canonicalFile }.getOrNull() ?: return false
        return file.absolutePath.startsWith(cacheRoot.absolutePath + File.separator)
    }

    /**
     * Reads this app's logs without the privileged service so log export still
     * works after Shizuku or the control process goes away.
     */
    @JvmStatic
    fun localLogcat(): ParcelFileDescriptor? = runCatching {
        val process = ProcessBuilder(
            "logcat",
            "-d",
            "-v",
            "threadtime",
            "--pid=${android.os.Process.myPid()}",
        ).redirectErrorStream(true).start()
        val (reader, writer) = ParcelFileDescriptor.createPipe()
        thread {
            try {
                process.inputStream.use { input ->
                    ParcelFileDescriptor.AutoCloseOutputStream(writer).use { output ->
                        input.copyTo(output)
                    }
                }
                process.waitFor()
            } catch (error: Throwable) {
                runCatching { writer.close() }
                runCatching { process.destroyForcibly() }
            }
        }
        reader
    }.getOrNull()

    /**
     * Builds a plain-text device snapshot without the privileged service so
     * the log export can include it even when Shizuku is unavailable.
     */
    @JvmStatic
    fun deviceInfo(): String? {
        val context = agentContext ?: return null
        return runCatching { renderDeviceInfo(context) + "\n" + ScheduleAlarmManager.diagnostics(context) }.getOrNull()
    }

    /**
     * The subset of package and device facts the Rust startup banner needs, as
     * JSON so both sides agree on field names instead of a positional format.
     */
    @JvmStatic
    fun environmentInfo(): String? {
        val context = agentContext ?: return null
        return runCatching {
            val packageInfo = context.packageManager.getPackageInfo(context.packageName, 0)
            val deviceName = deviceName()
            JSONObject().apply {
                put("time", DEVICE_TIME_FORMAT.format(java.time.ZonedDateTime.now()))
                put("device", deviceName)
                put("android", Build.VERSION.RELEASE)
                put("sdkInt", Build.VERSION.SDK_INT)
                put("abi", Build.SUPPORTED_ABIS.joinToString())
                put("versionName", packageInfo.versionName ?: UNKNOWN)
                put("versionCode", packageInfo.longVersionCode)
                put("buildType", if (BuildConfig.DEBUG) "debug" else "release")
            }.toString()
        }.getOrNull()
    }

    /** Reinstalls the bundled Project Interface and returns its new root. */
    @JvmStatic
    fun reinstallProjectInterface(): String? {
        val context = agentContext ?: return null
        return runCatching {
            PiInstaller.reinstall(context)?.absolutePath
        }.onFailure { error ->
            android.util.Log.w("MaaTauriAndroidProject", "Project Interface reinstall failed", error)
        }.getOrNull()
    }

    /**
     * Display settings that can break image recognition, as JSON. Smart
     * resolution is checked by the privileged service; eye-comfort mode is read
     * directly here because its keys differ by OEM. Probe failures are
     * advisory and never block a run.
     */
    @JvmStatic
    fun displayHazards(): String? {
        val context = agentContext ?: return null
        return runCatching {
            JSONObject().apply {
                put("smartResolution", ControlHost.isSmartResolutionEnabled())
                put("adbInputRestricted", AdbInputSettings.restricted())
                put(
                    "eyeProtectionSource",
                    EyeProtectionDetector.detect(context) ?: JSONObject.NULL,
                )
            }.toString()
        }.getOrNull()
    }

    @JvmStatic
    fun enableAdbInput(): Boolean = AdbInputSettings.enableWithRoot()

    @JvmStatic
    fun openDeveloperSettings(): Boolean = runCatching {
        val context = requireNotNull(agentContext)
        context.startActivity(Intent(android.provider.Settings.ACTION_APPLICATION_DEVELOPMENT_SETTINGS)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        true
    }.getOrDefault(false)

    /**
     * Physical-pixel top/bottom insets the web layer must keep clear of (system
     * bars and display cutouts), as JSON. Layout insets stay owned by the web
     * layer: CSS `env(safe-area-inset-*)` reads zero on older WebViews, so the
     * frontend pulls these values over IPC and applies them itself. This only
     * reads numbers - it never pads the webview or consumes insets, which would
     * break Chromium's own env()/keyboard tracking (see MainActivity).
     */
    @JvmStatic
    fun windowInsets(): String? {
        val activity = hostActivity?.get() ?: return null
        val insets = activity.window.decorView.rootWindowInsets ?: return null
        return runCatching {
            val bars = WindowInsetsCompat.toWindowInsetsCompat(insets).getInsets(
                WindowInsetsCompat.Type.systemBars()
                    or WindowInsetsCompat.Type.displayCutout(),
            )
            JSONObject().apply {
                put("top", bars.top)
                put("bottom", bars.bottom)
            }.toString()
        }.getOrNull()
    }

    private fun renderDeviceInfo(context: Context): String {
        val packageInfo = context.packageManager.getPackageInfo(context.packageName, 0)
        val divider = "=".repeat(60)
        return buildString {
            append(divider).append('\n')
            append("=== MaaTauriAndroid Device & App Info ===\n")
            append("Export Time : ").append(DEVICE_TIME_FORMAT.format(java.time.ZonedDateTime.now())).append('\n')
            append("App         : ").append(context.packageName).append('\n')
            append("Version     : ").append(packageInfo.versionName)
                .append(" (").append(packageInfo.longVersionCode).append(")\n")
            append("Device      : ").append(Build.MANUFACTURER).append(' ').append(Build.MODEL).append('\n')
            append("Android     : ").append(Build.VERSION.RELEASE)
                .append(" (API ").append(Build.VERSION.SDK_INT).append(")\n")
            append("Security    : ").append(Build.VERSION.SECURITY_PATCH).append('\n')
            append("ABI         : ").append(Build.SUPPORTED_ABIS.joinToString()).append('\n')
            append("--- Device ---\n")
            append("Screen      : ").append(screenInfo(context)).append('\n')
            append("RAM         : ").append(memoryInfo(context)).append('\n')
            append("Storage     : ").append(storageInfo(context)).append('\n')
            append("Battery Opt : ").append(batteryOptimization(context)).append('\n')
            append("SELinux     : ").append(selinuxMode()).append('\n')
            append(divider).append('\n')
        }
    }

    private fun deviceName(): String {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val productName = runCatching {
                Build::class.java.getMethod("getDeviceProductName").invoke(null) as? String
            }.getOrNull()
            if (!productName.isNullOrBlank()) return productName
        }
        return DeviceIdentity.marketName
    }

    private fun systemProperty(key: String): String? = runCatching {
        Class.forName("android.os.SystemProperties")
            .getMethod("get", String::class.java)
            .invoke(null, key) as? String
    }.getOrNull()?.takeIf { it.isNotBlank() }

    @Suppress("DEPRECATION")
    private fun screenInfo(context: Context): String = runCatching {
        val metrics = context.resources.displayMetrics
        val wm = context.getSystemService(Context.WINDOW_SERVICE) as WindowManager
        val refresh = wm.defaultDisplay.refreshRate
        "${metrics.widthPixels} x ${metrics.heightPixels} @ " +
            "%.0f".format(Locale.US, refresh) +
            "Hz (density ${metrics.densityDpi}dpi)"
    }.getOrDefault(UNKNOWN)

    private fun memoryInfo(context: Context): String = runCatching {
        val am = context.getSystemService(Context.ACTIVITY_SERVICE) as ActivityManager
        val info = ActivityManager.MemoryInfo()
        am.getMemoryInfo(info)
        "${formatGb(info.totalMem)} total, ${formatGb(info.availMem)} free"
    }.getOrDefault(UNKNOWN)

    private fun storageInfo(context: Context): String = runCatching {
        val dir = context.filesDir
        "${formatGb(dir.usableSpace)} usable / ${formatGb(dir.totalSpace)} total"
    }.getOrDefault(UNKNOWN)

    private fun batteryOptimization(context: Context): String = runCatching {
        val pm = context.getSystemService(Context.POWER_SERVICE) as PowerManager
        if (pm.isIgnoringBatteryOptimizations(context.packageName)) {
            "ignored (app exempt)"
        } else {
            "NOT ignored"
        }
    }.getOrDefault(UNKNOWN)

    private fun selinuxMode(): String = runCatching {
        when (File("/sys/fs/selinux/enforce").readText().trim()) {
            "1" -> "enforcing"
            "0" -> "permissive"
            else -> UNKNOWN
        }
    }.getOrDefault(UNKNOWN)

    private fun formatGb(bytes: Long): String =
        "%.1f GB".format(Locale.US, bytes / 1024f / 1024f / 1024f)

    /**
     * Copies the log archive into the system Downloads collection and opens the
     * share sheet for it. Returns the display name of the saved copy, or null
     * when the export could not be completed. On API < 29 MediaStore.Downloads
     * does not exist, so the archive is copied into the app external files dir
     * instead; no share sheet is opened there.
     */
    @JvmStatic
    fun exportLogs(archivePath: String): String? {
        return exportFile(archivePath, "application/zip")
    }

    /**
     * 悬浮面板的「导出日志」。前台运行盖住屏幕时 WebView 够不着，所以面板直接
     * 让 Rust 打包，再走和 WebView 导出同一条 Downloads / 分享链路。打包是阻塞
     * 的 zip 写入，放后台线程；面板本身没有能挂提示的位置，结果用 toast 反馈。
     * 返回值只表示任务是否已经派出去。
     */
    @JvmStatic
    fun exportRunLogs(): Boolean {
        val context = agentContext ?: return false
        thread(start = true, name = "mta-run-log-export") {
            val name = runCatching { nativeExportRunLogs() }.getOrNull()
            mainHandler.post {
                val message = if (name.isNullOrBlank()) {
                    context.getString(R.string.overlay_export_failed)
                } else {
                    context.getString(R.string.overlay_export_saved, name)
                }
                Toast.makeText(context, message, Toast.LENGTH_SHORT).show()
            }
        }
        return true
    }

    /**
     * Copies a private app file into the system Downloads collection and opens
     * the share sheet. Returns the display name of the saved copy, or null
     * when the export could not be completed. On API < 29 MediaStore.Downloads
     * does not exist, so the file is copied into the app external files dir
     * instead; no share sheet is opened there.
     */
    @JvmStatic
    fun exportFile(path: String, mime: String): String? {
        val context = agentContext ?: return null
        if (mime.isBlank()) return null
        val source = File(path)
        if (!source.isFile) return null
        return runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                val uri = copyToDownloads(context, source, mime)
                val displayName = queryDisplayName(context, uri) ?: source.name
                startShare(context, uri, displayName, mime)
                displayName
            } else {
                val fallback = File(
                    requireNotNull(context.getExternalFilesDir(null)) {
                        "external files directory is unavailable"
                    },
                    source.name,
                )
                source.copyTo(fallback, overwrite = true)
                source.name
            }
        }.getOrNull()
    }

    private fun copyToDownloads(context: Context, source: File, mime: String): Uri {
        val resolver = context.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, source.name)
            put(MediaStore.MediaColumns.MIME_TYPE, mime)
            put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
            put(MediaStore.MediaColumns.IS_PENDING, 1)
        }
        val uri = requireNotNull(
            resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values),
        ) { "MediaStore rejected the download entry" }
        try {
            resolver.openOutputStream(uri)?.use { output ->
                source.inputStream().use { input -> input.copyTo(output) }
            } ?: throw IOException("could not open output stream for $uri")
            values.clear()
            values.put(MediaStore.MediaColumns.IS_PENDING, 0)
            resolver.update(uri, values, null, null)
            return uri
        } catch (error: Throwable) {
            resolver.delete(uri, null, null)
            throw error
        }
    }

    private fun queryDisplayName(context: Context, uri: Uri): String? {
        return context.contentResolver.query(
            uri,
            arrayOf(MediaStore.MediaColumns.DISPLAY_NAME),
            null,
            null,
            null,
        )?.use { cursor ->
            if (cursor.moveToFirst()) cursor.getString(0) else null
        }
    }

    private fun startShare(context: Context, uri: Uri, title: String, mime: String) {
        val share = Intent(Intent.ACTION_SEND).apply {
            type = mime
            putExtra(Intent.EXTRA_STREAM, uri)
            // Chooser targets read the stream through ClipData on some versions,
            // so grant read access on both surfaces.
            clipData = ClipData.newRawUri(title, uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        context.startActivity(
            Intent.createChooser(share, title).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }

    @JvmStatic
    fun agentDescriptor(): String? {
        return runCatching {
            agentContext?.assets?.open("agent/runtime.json")?.bufferedReader()?.use { it.readText() }
        }.getOrNull()
    }

    @JvmStatic
    fun openAgentAsset(name: String): ParcelFileDescriptor? {
        val context = requireNotNull(agentContext) { "the agent bridge context is missing" }
        val asset = context.assets.open(name)
        val file = File.createTempFile("agent-asset-", ".zip", context.cacheDir)
        file.outputStream().use { destination -> asset.use { it.copyTo(destination) } }
        val descriptor = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
        file.delete()
        return descriptor
    }

    @JvmStatic
    fun agentNativeLibraryDir(): String {
        return requireNotNull(agentContext).applicationInfo.nativeLibraryDir
    }

    /** App and shell/root subprocesses share this directory; internal filesDir is app-only. */
    @JvmStatic
    fun sharedUserDataDirectory(): String? = runCatching {
        val context = requireNotNull(agentContext)
        val external = context.getExternalFilesDir(null) ?: return@runCatching null
        val directory = File(external, "user-data")
        check(directory.isDirectory || directory.mkdirs()) { "could not create shared user data directory" }
        check(directory.canRead() && directory.canWrite()) { "shared user data directory is unavailable" }
        directory.absolutePath
    }.getOrNull()

    @JvmStatic
    fun nativeLibraryPath(name: String): String {
        val context = requireNotNull(agentContext) { "the runtime bridge context is missing" }
        val libraryDir = context.applicationInfo.nativeLibraryDir
        if (libraryDir.isNotEmpty()) {
            val library = File(libraryDir, System.mapLibraryName(name))
            if (library.isFile) return library.absolutePath
        }

        val abi = requireNotNull(Build.SUPPORTED_ABIS.firstOrNull()) {
            "the device does not report a supported ABI"
        }
        val sourceDir = requireNotNull(context.applicationInfo.sourceDir) {
            "the application APK path is missing"
        }
        // Rust dlopen cannot open APK-internal paths. This remains as a clear
        // diagnostic for a build that did not use legacy native-library packaging.
        return "$sourceDir!/lib/$abi/lib$name.so"
    }

    @JvmStatic
    fun startVirtualDisplay(width: Int, height: Int, dpi: Int): Boolean {
        // Native display recreation invalidates its EGL output as well. Detach before
        // releasing the encoder so a replacement never inherits a released Surface.
        invalidatePipDisplay()
        VirtualDisplayStreamHost.stop()
        val displayId = runCatching {
            controlCall("startVirtualDisplay", START_VIRTUAL_DISPLAY_TIMEOUT_MS) {
                ControlHost.startVirtualDisplay(width, height, dpi)
            }
        }.onFailure { error ->
            Log.e(LOG_TAG, "Could not start the virtual display", error)
        }.getOrDefault(-1)
        if (displayId < 0) return false

        ControlHost.configure(displayId, width, height)
        configureScreen(width, height)
        setActiveDisplay(displayId)
        PreviewRouter.start(VirtualDisplayStreamHost.start(width, height))
        val display = intArrayOf(displayId, width, height)
        pipDisplay = display
        mainHandler.post {
            if (pipDisplay === display) {
                displayPreviewVisible = false
                refreshDisplayWakeLock()
                (hostActivity?.get() as? MainActivity)?.pipController
                    ?.displayStarted(displayId, width, height)
            }
        }
        return true
    }

    @JvmStatic
    fun stopVirtualDisplay(): Boolean {
        invalidatePipDisplay()
        VirtualDisplayStreamHost.stop()
        val stopped = runCatching {
            controlCall("stopVirtualDisplay", VIRTUAL_DISPLAY_CALL_TIMEOUT_MS) {
                ControlHost.stopVirtualDisplay()
            }
        }.onFailure { error ->
            Log.e(LOG_TAG, "Could not stop the virtual display", error)
        }.isSuccess
        val width = physicalScreenWidth
        val height = physicalScreenHeight
        if (width > 0 && height > 0) {
            ControlHost.configure(0, width, height)
            configureScreen(width, height)
        }
        setActiveDisplay(0)
        return stopped
    }

    @JvmStatic
    fun virtualDisplayStatus(): IntArray {
        val status = runCatching {
            controlCall("virtualDisplayStatus", VIRTUAL_DISPLAY_CALL_TIMEOUT_MS) {
                ControlHost.virtualDisplayStatus()
            }
        }.getOrNull() ?: intArrayOf(0, -1, 0, 0, 0)
        val capabilities = if (status[0] != 0) {
            runCatching {
                controlCall("virtualDisplayCapabilities", VIRTUAL_DISPLAY_CALL_TIMEOUT_MS) {
                    ControlHost.current()?.virtualDisplayCapabilities()
                }
            }.getOrNull()
        } else null
        return status + (capabilities?.takeIf { it.size == 4 } ?: intArrayOf(-1, -1, -1, -1))
    }

    private fun <T> controlCall(call: String, timeoutMs: Long, block: () -> T): T {
        val pending = controlCallExecutor.submit(Callable { block() })
        return try {
            pending.get(timeoutMs, TimeUnit.MILLISECONDS)
        } catch (error: TimeoutException) {
            lastControlCallFailure = "$call did not return within ${timeoutMs}ms"
            val appDump = ThreadDump.capture()
            val serviceDump = controlClient?.dumpThreads(CONTROL_DIAGNOSTIC_TIMEOUT_MS)
            val dump = buildString {
                if (appDump.isNotEmpty()) appendLine("app:\n$appDump")
                if (!serviceDump.isNullOrEmpty()) appendLine("service:\n$serviceDump")
            }.trim()
            Log.e(LOG_TAG, lastControlCallFailure.orEmpty(), error)
            pending.cancel(true)
            controlClient?.recoverStuckService(call, dump)
            throw IllegalStateException(lastControlCallFailure, error)
        } catch (error: ExecutionException) {
            throw error.cause ?: error
        }
    }

    /**
     * SurfaceFlinger may suspend idle streams. Acquire only for a run or a visible
     * preview; retaining an idle virtual display must not prevent natural sleep.
     */
    private fun acquireVirtualDisplayWakeLock() {
        val context = agentContext ?: return
        val powerManager = context.getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
        val lock = runCatching {
            powerManager.newWakeLock(
                PowerManager.SCREEN_BRIGHT_WAKE_LOCK or PowerManager.ACQUIRE_CAUSES_WAKEUP,
                "mta:virtualDisplayStream",
            )
        }.getOrNull() ?: return

        lock.setReferenceCounted(false)
        runCatching { lock.acquire() }
        wakeLock?.let { previous ->
            runCatching {
                if (previous.isHeld) previous.release()
            }
        }
        wakeLock = lock
    }

    private fun releaseVirtualDisplayWakeLock() {
        val lock = wakeLock
        wakeLock = null
        runCatching {
            if (lock?.isHeld == true) lock.release()
        }
    }

    /**
     * One frame-rate sample from the privileged service, or -1 when unknown.
     * No log on failure on purpose: the caller treats -1 as its cue to use its
     * own frame counter.
     */
    @JvmStatic
    fun gameFps(): Float {
        return runCatching {
            ControlHost.current()?.gameFps() ?: -1f
        }.getOrDefault(-1f)
    }

    /**
     * One display-state snapshot for run diagnostics, or null when the
     * privileged service cannot be asked. No log on failure on purpose: the
     * caller skips diagnostics entirely in that case.
     */
    @JvmStatic
    fun targetAppState(displayId: Int): String? {
        return runCatching {
            ControlHost.current()?.targetAppState(displayId)
        }.getOrNull()
    }

    @JvmStatic
    fun virtualDisplayStreamUrl(): String? = VirtualDisplayStreamHost.streamUrl()

    @JvmStatic
    fun setVirtualDisplayTouchMarkers(enabled: Boolean): IntArray {
        return runCatching {
            ControlHost.current()?.setTouchMarkersEnabled(enabled) ?: IntArray(0)
        }.onFailure { error ->
            android.util.Log.w("MaaTauriAndroidControl", "Touch marker update failed", error)
        }.getOrDefault(IntArray(0))
    }

    @JvmStatic
    fun dispatchVirtualDisplayTouch(
        displayId: Int,
        action: Int,
        x: Int,
        y: Int,
        contact: Int,
    ): Int {
        return runCatching {
            ControlHost.current()?.dispatchInputDetailed(
                displayId,
                action,
                x,
                y,
                contact,
                0,
                null,
                null,
                false,
            )?.code ?: -7
        }.onFailure { error ->
            android.util.Log.w("MaaTauriAndroidControl", "Virtual display touch dispatch failed", error)
        }.getOrDefault(-7)
    }

    @JvmStatic
    fun dispatchVirtualDisplayKey(
        displayId: Int,
        keyCode: Int,
        method: Int,
    ): Int {
        return runCatching {
            ControlHost.current()?.dispatchInputDetailed(
                displayId,
                method,
                0,
                0,
                0,
                keyCode,
                null,
                null,
                false,
            )?.code ?: -7
        }.onFailure { error ->
            android.util.Log.w("MaaTauriAndroidControl", "Virtual display key dispatch failed", error)
        }.getOrDefault(-7)
    }

    @JvmStatic
    external fun configureScreen(width: Int, height: Int)

    @JvmStatic
    external fun setActiveDisplay(displayId: Int)

    @JvmStatic
    external fun setControlState(state: Int)

    /** 提权控制单元状态：0 启动中 / 1 不可用 / 2 未授权 / 3 已连接 / 4 断开 / 5 出错。 */
    @JvmStatic
    external fun privilegedControlState(): Int

    /**
     * 新提权进程替上个进程翻出的死亡系统日志；Rust 侧落盘并挂到运行日志与遥测上。
     * [reason] 是死亡原因，[logDump] 是提权侧过滤后的日志文本。
     */
    @JvmStatic
    external fun reportServiceDeathForensics(reason: String, logDump: String)

    /**
     * The privileged process died or was replaced. Rust stops a preparing or
     * running session immediately, before a quick reconnect can hide the loss.
     */
    @JvmStatic
    external fun reportControlServiceLost()

    @JvmStatic
    external fun setPrivilegedBackend(backend: String)

    @JvmStatic
    external fun initializeSecretBridge(): Boolean

    @JvmStatic
    external fun reportPreparationState(stateJson: String)

    @JvmStatic
    external fun scheduleRulesJson(): String?

    @JvmStatic
    external fun recordMissedSchedule(ruleId: String, scheduledAtMs: Long, rebooted: Boolean): Int

    @JvmStatic
    external fun isAppReady(): Boolean

    @JvmStatic
    external fun isProjectReady(): Boolean

    @JvmStatic
    external fun isEngineReady(): Boolean

    @JvmStatic
    external fun isPreparationFailed(): Boolean

    @JvmStatic
    external fun recordScheduleForegroundServiceDenied(
        ruleId: String,
        scheduledTimeMs: Long,
    ): Int

    @JvmStatic
    external fun startScheduledRun(ruleId: String, scheduledTimeMs: Long): Int

    /** 悬浮遥控层的停止按钮；返回值只表示请求是否被受理。 */
    @JvmStatic
    external fun requestRunStop(): Int

    /** 悬浮遥控层导出日志；返回存进 Downloads 的显示名，失败返回 null。 */
    @JvmStatic
    external fun nativeExportRunLogs(): String?

    private const val SHIZUKU_PACKAGE = "moe.shizuku.privileged.api"
    private const val SHIZUKU_BUNDLED_FILE = "shizuku.apk"
    private const val UNKNOWN = "unknown"

    /** RuntimeBridge 内部请求码：目前只有通知权限这一处会发起 requestPermissions */
    private const val NOTIFICATION_PERMISSION_REQUEST = 2101
    private const val APK_MIME_TYPE = "application/vnd.android.package-archive"
    private val DEVICE_TIME_FORMAT =
        DateTimeFormatter.ofPattern("yyyy-MM-dd HH:mm:ss.SSS (Z)", Locale.US)
}
