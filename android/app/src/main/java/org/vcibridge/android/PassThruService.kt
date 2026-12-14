package org.vcibridge.android

import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.os.Binder
import android.os.Bundle
import android.os.IBinder
import android.os.ParcelFileDescriptor
import org.vcibridge.passthru.IPassThruService
import org.vcibridge.passthru.PassThru

/**
 * The Android pass-thru service (android/spec/PROTOCOL.md): other apps open
 * a J2534 session on the adapter connected here. Sessions are served by the
 * Rust core (src/session.rs) through the same C ABI as the desktop DLL.
 */
class PassThruService : Service() {
    private val binder = object : IPassThruService.Stub() {
        override fun getInfo(): Bundle {
            val ui = Link.ui.value
            return Bundle().apply {
                putInt(PassThru.KEY_SPEC_VERSION, PassThru.SPEC_VERSION)
                putString(PassThru.KEY_IMPLEMENTER, getString(R.string.app_name))
                putBoolean(PassThru.KEY_DEVICE_CONNECTED, ui.phase == Phase.Connected)
                putString(PassThru.KEY_DEVICE_NAME, ui.dev?.name)
                putString(PassThru.KEY_FIRMWARE, ui.firmware)
                putString(PassThru.KEY_ACTIVE_CLIENT, VciCore.sessionClient())
                putString(PassThru.KEY_ADAPTER_PROFILE, ui.dev?.profile)
                putString(PassThru.KEY_ACTIVE_PERSONA, VciCore.activePersona())
                if (ui.phase == Phase.Connected) {
                    putIntArray(PassThru.KEY_PROTOCOLS, VciCore.supportedProtocols())
                }
            }
        }

        override fun openSession(client: Bundle?, result: Bundle): ParcelFileDescriptor? {
            val ctx = this@PassThruService
            val pkg = packageManager.getPackagesForUid(Binder.getCallingUid())?.firstOrNull()
                ?: return refuse(result, PassThru.ERR_FAILED, "Unknown calling app")
            val label = Consent.appLabel(ctx, pkg)
            if (!Consent.isGranted(ctx, pkg)) {
                Link.log("Session request from $label: waiting for consent")
                return refuse(
                    result, PassThru.STATUS_CONSENT_REQUIRED,
                    "Allow $label to use the adapter in VCI Bridge", Consent.requestIntent(ctx, pkg),
                )
            }

            // Handle any existing session first:
            // - Same calling package reconnecting (e.g. app restarted or rebound): replace its stale session silently.
            // - Different app holding the adapter: pop up a modal asking whether to drop the other session or refuse.
            val existingClient = VciCore.sessionClient()
            if (existingClient != null) {
                val existingPkg = VciCore.sessionPackage()
                if (existingPkg == pkg) {
                    Link.log("Replacing previous session for $label ($pkg)")
                    VciCore.dropActiveSession()
                    Link.refreshSession()
                } else {
                    Link.log("Session conflict: $existingClient active, $label requested")
                    return refuse(
                        result,
                        PassThru.ERR_DEVICE_IN_USE,
                        "The adapter is in use by $existingClient",
                        Consent.takeoverIntent(ctx, pkg, existingClient),
                    )
                }
            }

            // Auto-connect to the last-used (or sole paired) adapter directly in the background
            // without sending the user to VCI Bridge after initial setup.
            val (connected, connectErr) = Link.ensureConnectedBlocking(ctx)
            if (!connected) {
                val remembered = Link.preferredAutoAdapter(ctx)
                val msg = if (remembered == null) {
                    "Select your VCI adapter in VCI Bridge."
                } else {
                    connectErr ?: "Could not connect to ${remembered.name}. Verify it is plugged into the vehicle OBD port."
                }
                return refuse(result, PassThru.ERR_DEVICE_NOT_CONNECTED, msg, openApp(pkg))
            }

            val (ours, theirs) = ParcelFileDescriptor.createSocketPair()
            val rc = VciCore.serveSessionWithPersona(
                ours.detachFd(),
                label,
                pkg,
                Consent.autoMatchClients(ctx),
                Consent.clientPersona(ctx, pkg),
            )
            if (rc != 0) {
                theirs.close()
                val active = VciCore.sessionClient() ?: "another app"
                val activePkg = VciCore.sessionPackage()
                val resolution = if (rc == PassThru.ERR_DEVICE_IN_USE && activePkg != pkg) {
                    Consent.takeoverIntent(ctx, pkg, active)
                } else {
                    null
                }
                return refuse(result, rc, "The adapter is in use by $active", resolution)
            }
            Link.log("Session opened by $label ($pkg)")
            Link.refreshSession()
            result.putInt(PassThru.KEY_STATUS, PassThru.STATUS_OK)
            return theirs // closed on our side once parceled (return value)
        }
    }

    override fun onBind(intent: Intent): IBinder = binder

    private fun refuse(result: Bundle, status: Int, message: String, resolution: PendingIntent? = null): ParcelFileDescriptor? {
        result.putInt(PassThru.KEY_STATUS, status)
        result.putString(PassThru.KEY_MESSAGE, message)
        resolution?.let { result.putParcelable(PassThru.KEY_RESOLUTION, it) }
        return null
    }

    private fun openApp(pkg: String): PendingIntent = PendingIntent.getActivity(
        this,
        pkg.hashCode() xor 0x33CC33CC,
        // Do NOT set FLAG_ACTIVITY_NEW_TASK: clients launch this PendingIntent via
        // StartIntentSenderForResult, and NEW_TASK cancels the result immediately
        // instead of letting MainActivity finish(RESULT_OK) back to the caller.
        Intent(this, MainActivity::class.java)
            .putExtra(MainActivity.EXTRA_RETURN_ON_CONNECT, true)
            .putExtra(MainActivity.EXTRA_CALLER_PACKAGE, pkg),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
}
