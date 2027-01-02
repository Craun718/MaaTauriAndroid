package top.natsuu.mta

import android.content.res.Configuration
import android.os.Bundle
import android.webkit.WebView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.enableEdgeToEdge
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import top.natsuu.mta.pip.VirtualDisplayPipController

/**
 * Edge-to-edge only: [enableEdgeToEdge] plus the enforced edge-to-edge of targetSdk 36 lay the
 * webview out under the status and navigation bars, and window insets are deliberately left to
 * the web layer. Do not pad the webview or its container, and do not install an insets listener:
 * one registered through ViewCompat would replace the webview's own `onApplyWindowInsets`,
 * which Chromium relies on to track the soft keyboard and to compute `env(safe-area-inset-*)`.
 * Keeping clear of the bars is done in CSS with those env vars (see AGENTS.md, 系统栏适配).
 */
class MainActivity : TauriActivity() {
  val pipController by lazy { VirtualDisplayPipController(this) }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    pipController.bindWebView(webView)
  }

  override fun onUserLeaveHint() {
    super.onUserLeaveHint()
    pipController.onUserLeaveHint()
  }

  override fun onPictureInPictureModeChanged(active: Boolean, newConfig: Configuration) {
    super.onPictureInPictureModeChanged(active, newConfig)
    pipController.onModeChanged(active)
    RuntimeBridge.setDisplayPipVisible(active)
  }

  private val configurationFilePicker = registerForActivityResult(
    ActivityResultContracts.OpenDocument(),
  ) { uri ->
    RuntimeBridge.completeConfigurationFilePick(uri)
  }
  private val imageFilePicker = registerForActivityResult(
    ActivityResultContracts.OpenDocument(),
  ) { uri ->
    RuntimeBridge.completeImageFilePick(uri)
  }

  private val optionFilePicker = registerForActivityResult(
    ActivityResultContracts.OpenDocument(),
  ) { uri ->
    OptionPathPicker.complete(applicationContext, uri, directory = false)
  }
  private val optionDirectoryPicker = registerForActivityResult(
    ActivityResultContracts.OpenDocumentTree(),
  ) { uri ->
    OptionPathPicker.complete(applicationContext, uri, directory = true)
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    val splashScreen = installSplashScreen()
    StartupSplashGate.beginActivity()
    splashScreen.setKeepOnScreenCondition { StartupSplashGate.shouldKeep() }
    enableEdgeToEdge()
    RuntimeBridge.attachActivity(this)
    RuntimeBridge.registerConfigurationFilePicker { mimeTypes ->
      configurationFilePicker.launch(mimeTypes)
    }
    RuntimeBridge.registerImageFilePicker { mimeTypes ->
      imageFilePicker.launch(mimeTypes)
    }
    OptionPathPicker.register(
      file = { optionFilePicker.launch(arrayOf("*/*")) },
      directory = { optionDirectoryPicker.launch(null) },
    )
    RuntimeBridge.configureScreen(
        resources.displayMetrics.widthPixels,
        resources.displayMetrics.heightPixels,
    )
    super.onCreate(savedInstanceState)
  }

  override fun onDestroy() {
    pipController.destroy()
    RuntimeBridge.setVirtualDisplayLandscape(false)
    RuntimeBridge.detachActivity(this)
    if (!RunForegroundService.isRunning) {
      RuntimeBridge.stopVirtualDisplay()
    }
    super.onDestroy()
  }

  override fun onResume() {
    super.onResume()
    RuntimeBridge.setDisplayActivityResumed(true)
    AppPreparationManager.connectControl()
    runCatching { ScheduleAlarmManager.resyncIfExactAlarmAllowed(this) }
  }

  override fun onPause() {
    RuntimeBridge.setDisplayActivityResumed(false)
    super.onPause()
  }

  override fun onConfigurationChanged(newConfig: Configuration) {
    pipController.onModeChanged(isInPictureInPictureMode)
    super.onConfigurationChanged(newConfig)
    RuntimeBridge.logDebug(
      "Host configuration changed: orientation=${newConfig.orientation}",
    )
  }
}
