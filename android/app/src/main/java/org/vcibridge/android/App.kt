package org.vcibridge.android

import android.app.Application
import android.app.NotificationChannel
import android.app.NotificationManager
import java.io.File

class App : Application() {
    override fun onCreate() {
        super.onCreate()
        val log = driverLog(this)
        if (log.length() > MAX_LOG_BYTES) log.delete()
        VciCore.setLogFile(log.path, Settings.rpcTrace(this))
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(LinkService.CHANNEL, "Adapter link", NotificationManager.IMPORTANCE_LOW).apply {
                description = "Shown while an adapter is connected"
            },
        )
    }

    companion object {
        private const val MAX_LOG_BYTES = 8L shl 20
        fun driverLog(app: Application): File = File(app.filesDir, "vcibridge.log")
    }
}

/** Small persisted settings. */
object Settings {
    private const val PREFS = "settings"
    private const val RPC_TRACE = "rpc_trace"

    fun rpcTrace(ctx: android.content.Context): Boolean =
        ctx.getSharedPreferences(PREFS, android.content.Context.MODE_PRIVATE).getBoolean(RPC_TRACE, false)

    fun setRpcTrace(ctx: android.content.Context, on: Boolean) =
        ctx.getSharedPreferences(PREFS, android.content.Context.MODE_PRIVATE).edit().putBoolean(RPC_TRACE, on).apply()
}
