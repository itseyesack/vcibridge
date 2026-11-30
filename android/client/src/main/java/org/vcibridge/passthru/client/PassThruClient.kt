// SPDX-License-Identifier: Apache-2.0
package org.vcibridge.passthru.client

import android.app.ActivityOptions
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import androidx.core.app.ActivityOptionsCompat
import androidx.core.os.BundleCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import org.vcibridge.passthru.IPassThruService
import org.vcibridge.passthru.PassThru
import kotlin.coroutines.resume

/** An app that implements the pass-thru service. */
data class Implementer(val packageName: String, val serviceName: String, val label: String) {
    val component: ComponentName get() = ComponentName(packageName, serviceName)
}

/** Outcome of [PassThruClient.connect]. */
sealed interface SessionResult {
    /** The session is attached: the C API (`PassThruOpen` …) now goes to the implementer. */
    data class Attached(val implementer: Implementer) : SessionResult

    /** The user has to act first (allow this app, connect an adapter); launch [resolution], then retry. */
    data class NeedsUser(val status: Int, val message: String, val resolution: PendingIntent) : SessionResult

    data class Failed(val status: Int, val message: String) : SessionResult
}

/**
 * Client side of the Android pass-thru spec (android/spec/PROTOCOL.md).
 *
 * 1. [implementers] lists the apps offering the service.
 * 2. [connect] binds, opens a session and hands its socket to
 *    `libpassthru.so`. Native code then calls the J2534 functions there.
 * 3. [disconnect] ends the session.
 */
object PassThruClient {
    /**
     * Loads `libpassthru.so`. Replace before the first [connect] if the host
     * loads the library itself, e.g. `System.load(path)` from a custom
     * directory, so only one copy is ever loaded.
     */
    @Volatile
    var loadNative: () -> Unit = { System.loadLibrary("passthru") }

    private var loaded = false
    private var binding: Binding? = null

    private class Binding(val ctx: Context, val conn: ServiceConnection, val implementer: Implementer)

    private fun ensureLoaded() = synchronized(this) {
        if (!loaded) {
            loadNative()
            loaded = true
        }
    }

    fun implementers(ctx: Context): List<Implementer> {
        val pm = ctx.packageManager
        return pm.queryIntentServices(Intent(PassThru.ACTION_SERVICE), PackageManager.GET_META_DATA).mapNotNull {
            val si = it.serviceInfo ?: return@mapNotNull null
            Implementer(si.packageName, si.name, it.loadLabel(pm).toString())
        }
    }

    /** The implementer's [IPassThruService.getInfo], or null if it can't be reached. */
    suspend fun info(ctx: Context, implementer: Implementer): Bundle? =
        withBound(ctx, implementer, keep = false) { svc, _ -> svc.info }

    /**
     * Open a session with [implementer] and attach it to the native client.
     * The binding stays up while attached, so the implementer stays alive.
     */
    suspend fun connect(ctx: Context, implementer: Implementer, clientName: String): SessionResult {
        disconnect()
        val app = ctx.applicationContext
        return withBound(app, implementer, keep = true) { svc, conn ->
            val result = Bundle()
            val pfd = svc.openSession(Bundle().apply { putString(PassThru.KEY_CLIENT_NAME, clientName) }, result)
            if (pfd == null) {
                app.unbindService(conn)
                val status = result.getInt(PassThru.KEY_STATUS, PassThru.ERR_FAILED)
                val message = result.getString(PassThru.KEY_MESSAGE) ?: "Session refused (status 0x%X)".format(status)
                val resolution = BundleCompat.getParcelable(result, PassThru.KEY_RESOLUTION, PendingIntent::class.java)
                return@withBound if (resolution != null) {
                    SessionResult.NeedsUser(status, message, resolution)
                } else {
                    SessionResult.Failed(status, message)
                }
            }
            ensureLoaded()
            val rc = nativeAttach(pfd.detachFd())
            if (rc != 0) {
                app.unbindService(conn)
                return@withBound SessionResult.Failed(rc, "Session handshake failed (status 0x%X)".format(rc))
            }
            synchronized(this) { binding = Binding(app, conn, implementer) }
            SessionResult.Attached(implementer)
        } ?: SessionResult.Failed(PassThru.ERR_FAILED, "Couldn't reach ${implementer.label}")
    }

    /**
     * Options for launching a [SessionResult.NeedsUser] resolution from your
     * activity: on Android 14+ the launch needs your (foreground) app's
     * permission to start the implementer's screen.
     */
    @Suppress("DEPRECATION")
    fun resolutionOptions(): ActivityOptionsCompat {
        val o = ActivityOptionsCompat.makeBasic()
        if (Build.VERSION.SDK_INT >= 34) {
            o.setPendingIntentBackgroundActivityStartMode(ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOWED)
        }
        return o
    }

    /** End the session and unbind. */
    fun disconnect() {
        if (loaded) nativeDetach()
        synchronized(this) {
            binding?.let { runCatching { it.ctx.unbindService(it.conn) } }
            binding = null
        }
    }

    /** True while a session is attached and its socket is alive. */
    val isAttached: Boolean get() = loaded && nativeIsAttached()

    val attachedTo: Implementer? get() = synchronized(this) { binding?.implementer }

    /**
     * Bind, run [block] on a worker thread with the service, and unbind
     * afterwards unless [keep] (the block then owns the connection).
     */
    private suspend fun <T> withBound(
        ctx: Context,
        implementer: Implementer,
        keep: Boolean,
        block: (IPassThruService, ServiceConnection) -> T,
    ): T? {
        var conn: ServiceConnection? = null
        val binder: IBinder = suspendCancellableCoroutine { cont ->
            val c = object : ServiceConnection {
                override fun onServiceConnected(name: ComponentName, service: IBinder) {
                    if (cont.isActive) cont.resume(service)
                }

                override fun onServiceDisconnected(name: ComponentName) {}

                override fun onNullBinding(name: ComponentName) {
                    if (cont.isActive) cont.resume(NullBinder)
                }
            }
            conn = c
            val intent = Intent(PassThru.ACTION_SERVICE).setComponent(implementer.component)
            if (!ctx.bindService(intent, c, Context.BIND_AUTO_CREATE)) {
                runCatching { ctx.unbindService(c) }
                cont.resume(NullBinder)
            }
            cont.invokeOnCancellation { runCatching { ctx.unbindService(c) } }
        }
        val c = conn!!
        if (binder === NullBinder) return null
        return try {
            withContext(Dispatchers.IO) { block(IPassThruService.Stub.asInterface(binder), c) }
        } catch (e: Exception) {
            runCatching { ctx.unbindService(c) }
            null
        } finally {
            if (!keep) runCatching { ctx.unbindService(c) }
        }
    }

    private object NullBinder : android.os.Binder()

    @JvmStatic private external fun nativeAttach(fd: Int): Int
    @JvmStatic private external fun nativeDetach()
    @JvmStatic private external fun nativeIsAttached(): Boolean
}
