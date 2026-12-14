package org.vcibridge.android

import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import org.vcibridge.android.ui.Palette
import org.vcibridge.android.ui.VciTheme
import java.security.MessageDigest

/**
 * Which apps may open pass-thru sessions: the user's choice per package and
 * signing certificate (a reinstall signed by someone else must ask again).
 */
object Consent {
    private const val PREFS = "consent"
    private const val PROFILE_PREFS = "client_profiles"
    private const val KEY_AUTO_MATCH = "_auto_match_clients"
    const val EXTRA_PACKAGE = "package"
    const val EXTRA_ACTIVE_CLIENT = "active_client"

    fun isGranted(ctx: Context, pkg: String): Boolean {
        val digest = signingDigest(ctx, pkg) ?: return false
        return prefs(ctx).getString(pkg, null) == digest
    }

    fun grant(ctx: Context, pkg: String) {
        val digest = signingDigest(ctx, pkg) ?: return
        prefs(ctx).edit().putString(pkg, digest).apply()
        Link.log("Allowed ${appLabel(ctx, pkg)} ($pkg) to use the adapter")
    }

    fun revoke(ctx: Context, pkg: String) {
        prefs(ctx).edit().remove(pkg).apply()
        profilePrefs(ctx).edit().remove("label:$pkg").apply()
    }

    fun granted(ctx: Context): List<String> = prefs(ctx).all.keys.sorted()

    fun autoMatchClients(ctx: Context): Boolean =
        profilePrefs(ctx).getBoolean(KEY_AUTO_MATCH, true)

    fun setAutoMatchClients(ctx: Context, enabled: Boolean) {
        profilePrefs(ctx).edit().putBoolean(KEY_AUTO_MATCH, enabled).apply()
    }

    fun clientPersona(ctx: Context, pkg: String): String? =
        profilePrefs(ctx).getString("pkg:$pkg", null)?.takeIf { it.isNotBlank() }

    fun setClientPersona(ctx: Context, pkg: String, personaId: String?) {
        val ed = profilePrefs(ctx).edit()
        if (personaId.isNullOrBlank()) {
            ed.remove("pkg:$pkg")
        } else {
            ed.putString("pkg:$pkg", personaId)
        }
        ed.apply()
    }

    private fun profilePrefs(ctx: Context) = ctx.getSharedPreferences(PROFILE_PREFS, Context.MODE_PRIVATE)

    fun requestIntent(ctx: Context, pkg: String): PendingIntent = PendingIntent.getActivity(
        ctx, pkg.hashCode(),
        Intent(ctx, ConsentActivity::class.java).putExtra(EXTRA_PACKAGE, pkg),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    fun takeoverIntent(ctx: Context, pkg: String, activeClient: String): PendingIntent = PendingIntent.getActivity(
        ctx, pkg.hashCode() xor 0x5A5A5A5A,
        Intent(ctx, SessionTakeoverActivity::class.java)
            .putExtra(EXTRA_PACKAGE, pkg)
            .putExtra(EXTRA_ACTIVE_CLIENT, activeClient),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    fun appLabel(ctx: Context, pkg: String): String {
        val resolved = try {
            val pm = ctx.packageManager
            pm.getApplicationLabel(pm.getApplicationInfo(pkg, 0)).toString().takeIf { it.isNotBlank() }
        } catch (_: PackageManager.NameNotFoundException) {
            null
        }
        if (resolved != null) {
            profilePrefs(ctx).edit().putString("label:$pkg", resolved).apply()
            return resolved
        }
        return profilePrefs(ctx).getString("label:$pkg", null)?.takeIf { it.isNotBlank() } ?: pkg
    }

    private fun prefs(ctx: Context) = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    @Suppress("DEPRECATION")
    private fun signingDigest(ctx: Context, pkg: String): String? = try {
        val pm = ctx.packageManager
        val sig = if (Build.VERSION.SDK_INT >= 28) {
            pm.getPackageInfo(pkg, PackageManager.GET_SIGNING_CERTIFICATES).signingInfo?.apkContentsSigners?.firstOrNull()
        } else {
            pm.getPackageInfo(pkg, PackageManager.GET_SIGNATURES).signatures?.firstOrNull()
        }
        sig?.let { s -> MessageDigest.getInstance("SHA-256").digest(s.toByteArray()).joinToString("") { "%02x".format(it) } }
    } catch (_: PackageManager.NameNotFoundException) {
        null
    }
}

/** "Allow <app> to use the adapter?", launched by a client through its resolution intent. */
class ConsentActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val pkg = intent.getStringExtra(Consent.EXTRA_PACKAGE)
        if (pkg == null) {
            finish()
            return
        }
        val label = Consent.appLabel(this, pkg)
        setResult(RESULT_CANCELED)
        setContent {
            VciTheme {
                AlertDialog(
                    onDismissRequest = { finish() },
                    title = { Text("Allow $label to use the adapter?") },
                    text = {
                        Text(
                            "$label will be able to send diagnostic commands to the car through VCI Bridge, " +
                                "including commands that change ECU settings. Only allow apps you trust.",
                        )
                    },
                    confirmButton = {
                        Button(onClick = {
                            Consent.grant(this, pkg)
                            setResult(RESULT_OK)
                            finish()
                        }) { Text("Allow") }
                    },
                    dismissButton = { TextButton(onClick = { finish() }) { Text("Deny") } },
                    containerColor = Palette.Surface2,
                )
            }
        }
    }
}

/**
 * Modal shown when another app already holds an active pass-thru session:
 * lets the user choose whether to drop the other app's session or refuse.
 */
class SessionTakeoverActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val pkg = intent.getStringExtra(Consent.EXTRA_PACKAGE)
        if (pkg == null) {
            finish()
            return
        }
        val callerLabel = Consent.appLabel(this, pkg)
        val activeClient = intent.getStringExtra(Consent.EXTRA_ACTIVE_CLIENT)
            ?: VciCore.sessionClient()
            ?: "another app"
        setResult(RESULT_CANCELED)
        setContent {
            VciTheme {
                AlertDialog(
                    onDismissRequest = { finish() },
                    title = { Text("Adapter in use by $activeClient") },
                    text = {
                        Text(
                            "$activeClient currently has an active VCI session. " +
                                "Drop $activeClient's session and connect $callerLabel instead?",
                        )
                    },
                    confirmButton = {
                        Button(onClick = {
                            VciCore.dropActiveSession()
                            Link.refreshSession()
                            Link.log("Dropped $activeClient session for $callerLabel")
                            setResult(RESULT_OK)
                            finish()
                        }) { Text("Drop & Connect") }
                    },
                    dismissButton = { TextButton(onClick = { finish() }) { Text("Refuse") } },
                    containerColor = Palette.Surface2,
                )
            }
        }
    }
}
