package top.natsuu.mta

object MaaRuntime {
    @Volatile
    private var loaded = false

    @Synchronized
    fun load() {
        if (loaded) return
        System.loadLibrary("c++_shared")
        System.loadLibrary("MaaUtils")
        System.loadLibrary("opencv_world4")
        // libMaaFramework.so declares DT_NEEDED on both onnxruntime and ncnn;
        // load both explicitly from nativeLibraryDir before MaaFramework.
        System.loadLibrary("onnxruntime")
        System.loadLibrary("ncnn")
        System.loadLibrary("MaaFramework")
        System.loadLibrary("MaaAndroidNativeControlUnit")
        System.loadLibrary("maa_tauri_android_control")
        loaded = true
    }
}
