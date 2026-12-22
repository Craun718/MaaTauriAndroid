package top.natsuu.mta.control

import android.content.Context
import top.natsuu.mta.BuildConfig
import top.natsuu.mta.control.ControlServiceClient.Companion.BACKEND_ROOT
import top.natsuu.mta.control.ControlServiceClient.Companion.BACKEND_SHIZUKU

internal class PrivilegedBackends(enableRoot: Boolean, enableShizuku: Boolean) {
    val enabled: List<String> = buildList {
        if (enableShizuku) add(BACKEND_SHIZUKU)
        if (enableRoot) add(BACKEND_ROOT)
    }

    fun resolve(preferred: String?): String =
        if (preferred != null && preferred in enabled) preferred else enabled.first()

    companion object {
        val packaged = PrivilegedBackends(BuildConfig.ENABLE_ROOT, BuildConfig.ENABLE_SHIZUKU)
        private const val PREFERENCES_NAME = "privileged_backend"
        private const val PREFERENCES_KEY = "backend"

        fun readSelection(context: Context): String =
            packaged.resolve(preferences(context).getString(PREFERENCES_KEY, null))

        fun saveSelection(context: Context, backend: String) {
            preferences(context).edit().putString(PREFERENCES_KEY, backend).apply()
        }

        private fun preferences(context: Context) =
            context.getSharedPreferences(PREFERENCES_NAME, Context.MODE_PRIVATE)
    }
}
