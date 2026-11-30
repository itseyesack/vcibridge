package org.vcibridge.android

import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

/**
 * Foreground service (type connectedDevice) that keeps the process, and so
 * the adapter link, alive while the app is in the background. The link
 * itself lives in [Link]; this only shows its state and offers Disconnect.
 */
class LinkService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        goForeground(Link.ui.value)
        scope.launch {
            Link.ui.collect { ui ->
                getSystemService(NotificationManager::class.java).notify(ID, notification(ui))
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        goForeground(Link.ui.value)
        if (intent?.action == ACTION_DISCONNECT) Link.disconnect(this)
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }

    private fun goForeground(ui: LinkUi) {
        val type = if (Build.VERSION.SDK_INT >= 29) ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE else 0
        ServiceCompat.startForeground(this, ID, notification(ui), type)
    }

    private fun notification(ui: LinkUi): Notification {
        val name = ui.dev?.name ?: "adapter"
        val (title, text) = when (ui.phase) {
            Phase.Connecting -> "Connecting" to "Connecting to $name…"
            Phase.Connected -> "Adapter connected" to "$name · ${Link.volts(ui.vbattMv)}"
            Phase.Failed -> "Not connected" to (ui.error ?: "Connection failed")
            Phase.Idle -> "Not connected" to "No adapter"
        }
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val disconnect = PendingIntent.getService(
            this, 1, Intent(this, LinkService::class.java).setAction(ACTION_DISCONNECT),
            PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_vci)
            .setContentTitle(title)
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            .addAction(0, "Disconnect", disconnect)
            .build()
    }

    companion object {
        const val CHANNEL = "link"
        private const val ID = 1
        private const val ACTION_DISCONNECT = "org.vcibridge.android.DISCONNECT"

        fun start(ctx: Context) =
            ContextCompat.startForegroundService(ctx, Intent(ctx, LinkService::class.java))

        fun stop(ctx: Context) {
            ctx.stopService(Intent(ctx, LinkService::class.java))
        }
    }
}
