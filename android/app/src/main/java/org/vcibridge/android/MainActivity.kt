package org.vcibridge.android

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.vcibridge.android.ui.AdapterScreen
import org.vcibridge.android.ui.LogScreen
import org.vcibridge.android.ui.Palette
import org.vcibridge.android.ui.TestScreen
import org.vcibridge.android.ui.VciTheme

class MainActivity : ComponentActivity() {
    companion object {
        const val EXTRA_RETURN_ON_CONNECT = "org.vcibridge.android.RETURN_ON_CONNECT"
        const val EXTRA_CALLER_PACKAGE = "org.vcibridge.android.CALLER_PACKAGE"
    }

    private var returnOnConnect by mutableStateOf(false)
    private var callerLabel by mutableStateOf<String?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        applyLaunchIntent(intent)
        enableEdgeToEdge()
        setContent {
            VciTheme {
                AppRoot(
                    returnOnConnect = returnOnConnect,
                    callerLabel = callerLabel,
                    onConnectedForCaller = {
                        returnOnConnect = false
                        setResult(RESULT_OK)
                        finish()
                    },
                )
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        applyLaunchIntent(intent)
    }

    private fun applyLaunchIntent(intent: Intent?) {
        val requested = intent?.getBooleanExtra(EXTRA_RETURN_ON_CONNECT, false) == true || callingActivity != null
        returnOnConnect = requested
        val callerPkg = intent?.getStringExtra(EXTRA_CALLER_PACKAGE) ?: callingActivity?.packageName
        callerLabel = if (requested && callerPkg != null) Consent.appLabel(this, callerPkg) else null
        if (requested) {
            setResult(RESULT_CANCELED)
        }
    }
}

/** Runtime permissions the Bluetooth side needs (notifications are optional). */
fun btPermissions(): List<String> =
    if (Build.VERSION.SDK_INT >= 31) {
        listOf(Manifest.permission.BLUETOOTH_CONNECT, Manifest.permission.BLUETOOTH_SCAN)
    } else {
        listOf(Manifest.permission.ACCESS_FINE_LOCATION)
    }

fun hasBtPermissions(ctx: Context) = btPermissions().all {
    ContextCompat.checkSelfPermission(ctx, it) == PackageManager.PERMISSION_GRANTED
}

private enum class Tab(val label: String, val icon: Int) {
    Adapter("Adapter", R.drawable.ic_vci),
    Test("Vehicle test", R.drawable.ic_test),
    Log("Log", R.drawable.ic_log),
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun AppRoot(
    returnOnConnect: Boolean = false,
    callerLabel: String? = null,
    onConnectedForCaller: () -> Unit = {},
) {
    val ctx = LocalContext.current
    var tab by rememberSaveable { mutableIntStateOf(0) }
    var granted by remember { mutableStateOf(hasBtPermissions(ctx)) }
    val askPermissions = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { granted = hasBtPermissions(ctx) }
    val request = {
        val all = btPermissions() +
            if (Build.VERSION.SDK_INT >= 33) listOf(Manifest.permission.POST_NOTIFICATIONS) else emptyList()
        askPermissions.launch(all.toTypedArray())
    }
    val link by Link.ui.collectAsStateWithLifecycle()

    LaunchedEffect(returnOnConnect) {
        if (returnOnConnect) {
            tab = 0
        }
    }
    LaunchedEffect(returnOnConnect, link.phase) {
        if (returnOnConnect && link.phase == Phase.Connected) {
            onConnectedForCaller()
        }
    }

    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            TopAppBar(
                title = {
                    Column {
                        Text("VCI Bridge", style = MaterialTheme.typography.titleLarge)
                        Text(
                            statusLine(link, callerLabel.takeIf { returnOnConnect }),
                            style = MaterialTheme.typography.labelMedium,
                            color = phaseColor(link.phase),
                        )
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(containerColor = Palette.Bg),
            )
        },
        bottomBar = {
            NavigationBar(containerColor = Palette.Chrome) {
                Tab.entries.forEachIndexed { i, t ->
                    NavigationBarItem(
                        selected = tab == i,
                        onClick = { tab = i },
                        icon = { Icon(painterResource(t.icon), contentDescription = null) },
                        label = { Text(t.label) },
                    )
                }
            }
        },
    ) { padding ->
        val m = Modifier.padding(padding)
        when (Tab.entries[tab]) {
            Tab.Adapter -> AdapterScreen(m, granted, request)
            Tab.Test -> TestScreen(m)
            Tab.Log -> LogScreen(m)
        }
    }
}

fun statusLine(ui: LinkUi, callerLabel: String? = null): String = when (ui.phase) {
    Phase.Idle -> if (callerLabel != null) "Select an adapter to return to $callerLabel" else "Not connected"
    Phase.Connecting -> "Connecting to ${ui.dev?.name}…"
    Phase.Connected -> "${ui.dev?.name} · ${Link.volts(ui.vbattMv)}"
    Phase.Failed -> "Connection failed"
}

fun phaseColor(p: Phase) = when (p) {
    Phase.Idle -> Palette.Idle
    Phase.Connecting -> Palette.Amber
    Phase.Connected -> Palette.Green
    Phase.Failed -> Palette.Red
}
