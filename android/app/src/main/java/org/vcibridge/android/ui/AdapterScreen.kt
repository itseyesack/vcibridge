package org.vcibridge.android.ui

import android.annotation.SuppressLint
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.core.content.IntentCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.vcibridge.android.Consent
import org.vcibridge.android.Dev
import org.vcibridge.android.Link
import org.vcibridge.android.LinkUi
import org.vcibridge.android.Phase
import org.vcibridge.android.VciCore
import org.vcibridge.android.phaseColor

@Composable
fun AdapterScreen(modifier: Modifier, granted: Boolean, requestPermissions: () -> Unit) {
    val ctx = LocalContext.current
    val link by Link.ui.collectAsStateWithLifecycle()
    val adapter = remember { ctx.getSystemService(BluetoothManager::class.java)?.adapter }
    var btOn by remember { mutableStateOf(adapter?.isEnabled == true) }
    var paired by remember { mutableStateOf(emptyList<Dev>()) }
    val found = remember { mutableStateListOf<Dev>() }
    var scanning by remember { mutableStateOf(false) }

    fun refresh() {
        btOn = adapter?.isEnabled == true
        paired = if (granted && btOn) bondedDevices(adapter) else emptyList()
    }

    // Bluetooth on/off, discovery results and bonding changes.
    DisposableEffect(granted) {
        refresh()
        val receiver = object : BroadcastReceiver() {
            @SuppressLint("MissingPermission")
            override fun onReceive(c: Context, i: Intent) {
                when (i.action) {
                    BluetoothDevice.ACTION_FOUND -> {
                        val d = IntentCompat.getParcelableExtra(i, BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                        val name = d?.name ?: return
                        if (found.none { it.address == d.address } && paired.none { it.address == d.address }) {
                            found += Dev(name, d.address, VciCore.profileForName(name), bonded = false)
                        }
                    }
                    BluetoothAdapter.ACTION_DISCOVERY_FINISHED -> scanning = false
                    else -> refresh()
                }
            }
        }
        val filter = IntentFilter().apply {
            addAction(BluetoothAdapter.ACTION_STATE_CHANGED)
            addAction(BluetoothDevice.ACTION_BOND_STATE_CHANGED)
            addAction(BluetoothDevice.ACTION_FOUND)
            addAction(BluetoothAdapter.ACTION_DISCOVERY_FINISHED)
        }
        ContextCompat.registerReceiver(ctx, receiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
        onDispose {
            ctx.unregisterReceiver(receiver)
            if (scanning) cancelDiscovery(adapter)
        }
    }
    val enableBt = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { refresh() }

    val supported = paired.filter { it.profile != null }
    val others = paired.filter { it.profile == null }
    val nearby = found.filter { it.profile != null }
    var showOthers by remember { mutableStateOf(false) }
    val busy = link.phase == Phase.Connecting

    LazyColumn(
        modifier.fillMaxSize(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item { StatusCard(link) }
        when {
            !granted -> item {
                NoticeCard(
                    "Bluetooth permission needed",
                    "VCI Bridge talks to the adapter over Bluetooth. Allow nearby-device access to list and connect adapters.",
                    "Allow",
                    requestPermissions,
                )
            }
            !btOn -> item {
                NoticeCard("Bluetooth is off", "Turn Bluetooth on to connect an adapter.", "Turn on") {
                    enableBt.launch(Intent(BluetoothAdapter.ACTION_REQUEST_ENABLE))
                }
            }
            else -> {
                item { SectionTitle("Paired adapters") }
                if (supported.isEmpty()) item {
                    Text(
                        "No paired adapter. Scan below, or pair it in Android's Bluetooth settings.",
                        color = Palette.Muted,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
                items(supported, key = { it.address }) { DeviceRow(it, link, busy) }

                item {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        SectionTitle("Nearby", Modifier.weight(1f))
                        if (scanning) {
                            CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                            Spacer(Modifier.width(12.dp))
                        }
                        TextButton(enabled = !busy, onClick = {
                            if (scanning) {
                                cancelDiscovery(adapter)
                                scanning = false
                            } else {
                                found.clear()
                                scanning = startDiscovery(adapter)
                            }
                        }) { Text(if (scanning) "Stop" else "Scan") }
                    }
                }
                if (nearby.isEmpty()) item {
                    Text(
                        if (scanning) "Looking for adapters…" else "Plug the adapter into the car to power it, then scan.",
                        color = Palette.Muted,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
                items(nearby, key = { it.address }) { DeviceRow(it, link, busy) }

                if (others.isNotEmpty()) item {
                    TextButton(onClick = { showOthers = !showOthers }) {
                        Text("${if (showOthers) "Hide" else "Show"} other paired devices (${others.size})")
                    }
                }
                if (showOthers) items(others, key = { it.address }) { DeviceRow(it, link, busy) }
            }
        }
        item { ClientProfilesSection() }
    }
}

@Composable
private fun ClientProfilesSection() {
    val ctx = LocalContext.current
    var autoMatch by remember { mutableStateOf(Consent.autoMatchClients(ctx)) }
    var grantedApps by remember { mutableStateOf(Consent.granted(ctx)) }
    val personas = remember {
        VciCore.availablePersonas()
            .lineSequence()
            .mapNotNull { line ->
                val parts = line.split('\t')
                if (parts.size >= 2) parts[0] to parts[1] else null
            }
            .toList()
    }

    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        SectionTitle("Client apps & profiles")
        Card(
            Modifier.fillMaxWidth(),
            colors = CardDefaults.cardColors(containerColor = Palette.Surface, contentColor = Palette.Text),
            shape = RoundedCornerShape(12.dp),
        ) {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text("Auto-match known software", style = MaterialTheme.typography.bodyLarge)
                    Text(
                        if (autoMatch) {
                            "Known apps use their recommended profile; others get Standard J2534-2."
                        } else {
                            "Off: every app receives strict Standard J2534-2 unless manually set."
                        },
                        color = Palette.Muted,
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
                Spacer(Modifier.width(12.dp))
                Switch(
                    checked = autoMatch,
                    onCheckedChange = {
                        autoMatch = it
                        Consent.setAutoMatchClients(ctx, it)
                    },
                )
            }
        }
        if (grantedApps.isEmpty()) {
            Text(
                "No client apps authorized yet. Approved apps appear here to choose an app profile.",
                color = Palette.Muted,
                style = MaterialTheme.typography.bodySmall,
            )
        } else {
            for (pkg in grantedApps) {
                var selected by remember(pkg) { mutableStateOf(Consent.clientPersona(ctx, pkg)) }
                var menuOpen by remember(pkg) { mutableStateOf(false) }
                val label = remember(pkg) { Consent.appLabel(ctx, pkg) }
                val activeLabel = selected?.let { id ->
                    personas.firstOrNull { it.first == id }?.second ?: id
                } ?: if (autoMatch) "Auto" else "Standard"
                Row(
                    Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(12.dp))
                        .background(Palette.Surface)
                        .padding(horizontal = 16.dp, vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(label, style = MaterialTheme.typography.bodyLarge)
                        if (label != pkg) {
                            Text(pkg, color = Palette.Muted, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                        }
                    }
                    Box {
                        OutlinedButton(onClick = { menuOpen = true }) {
                            Text(activeLabel)
                        }
                        DropdownMenu(expanded = menuOpen, onDismissRequest = { menuOpen = false }) {
                            DropdownMenuItem(
                                text = { Text(if (autoMatch) "Auto (recommended)" else "Default (Standard J2534-2)") },
                                onClick = {
                                    selected = null
                                    Consent.setClientPersona(ctx, pkg, null)
                                    menuOpen = false
                                },
                            )
                            for ((pid, plabel) in personas) {
                                DropdownMenuItem(
                                    text = { Text(plabel) },
                                    onClick = {
                                        selected = pid
                                        Consent.setClientPersona(ctx, pkg, pid)
                                        menuOpen = false
                                    },
                                )
                            }
                            DropdownMenuItem(
                                text = { Text("Revoke access", color = Palette.Red) },
                                onClick = {
                                    Consent.revoke(ctx, pkg)
                                    Consent.setClientPersona(ctx, pkg, null)
                                    grantedApps = Consent.granted(ctx)
                                    menuOpen = false
                                },
                            )
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun StatusCard(ui: LinkUi) {
    val ctx = LocalContext.current
    val session by Link.session.collectAsStateWithLifecycle()
    Card(
        Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = Palette.Surface, contentColor = Palette.Text),
        shape = RoundedCornerShape(16.dp),
    ) {
        Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Dot(phaseColor(ui.phase))
                Spacer(Modifier.width(10.dp))
                Text(
                    when (ui.phase) {
                        Phase.Idle -> "Not connected"
                        Phase.Connecting -> "Connecting…"
                        Phase.Connected -> "Connected"
                        Phase.Failed -> "Connection failed"
                    },
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.SemiBold,
                )
                if (ui.phase == Phase.Connecting) {
                    Spacer(Modifier.weight(1f))
                    CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                }
            }
            ui.dev?.let { dev ->
                InfoRow("Adapter", dev.name)
                dev.profile?.let { InfoRow("Profile", Link.profileLabel(it)) }
                InfoRow("Address", dev.address, mono = true)
            }
            if (ui.phase == Phase.Connected) {
                InfoRow("Firmware", ui.firmware ?: "n/a", mono = true)
                InfoRow("Battery", Link.volts(ui.vbattMv), valueColor = vbattColor(ui.vbattMv))
                session?.let { InfoRow("In use by", it, valueColor = Palette.Teal) }
            }
            if (ui.phase == Phase.Idle) {
                Text("Choose an adapter below.", color = Palette.Muted, style = MaterialTheme.typography.bodyMedium)
            }
            ui.error?.takeIf { ui.phase == Phase.Failed }?.let {
                Text(it, color = Palette.Red, style = MaterialTheme.typography.bodyMedium)
            }
            when (ui.phase) {
                Phase.Connecting, Phase.Connected -> OutlinedButton(onClick = { Link.disconnect(ctx) }) {
                    Text("Disconnect")
                }
                Phase.Failed -> Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    ui.dev?.let { dev -> Button(onClick = { Link.connect(ctx, dev) }) { Text("Retry") } }
                    OutlinedButton(onClick = { Link.disconnect(ctx) }) { Text("Dismiss") }
                }
                Phase.Idle -> {}
            }
        }
    }
}

@Composable
private fun DeviceRow(dev: Dev, link: LinkUi, busy: Boolean) {
    val ctx = LocalContext.current
    val current = link.dev?.address == dev.address &&
        (link.phase == Phase.Connected || link.phase == Phase.Connecting)
    val enabled = dev.profile != null && !busy && !current
    Row(
        Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(Palette.Surface)
            .clickable(enabled = enabled) { Link.connect(ctx, dev) }
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(dev.name, style = MaterialTheme.typography.bodyLarge, color = if (dev.profile != null) Palette.Text else Palette.Dim)
            Text(
                dev.profile?.let(Link::profileLabel) ?: "Not a supported adapter",
                style = MaterialTheme.typography.bodySmall,
                color = Palette.Muted,
            )
            Text(dev.address, style = MaterialTheme.typography.bodySmall, color = Palette.Dim, fontFamily = FontFamily.Monospace)
        }
        when {
            current && link.phase == Phase.Connected -> Text("Connected", color = Palette.Green, style = MaterialTheme.typography.labelLarge)
            current -> CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
            dev.profile != null -> TextButton(enabled = enabled, onClick = { Link.connect(ctx, dev) }) { Text("Connect") }
        }
    }
}

@Composable
fun SectionTitle(text: String, modifier: Modifier = Modifier) {
    Text(
        text.uppercase(),
        modifier.padding(top = 8.dp),
        style = MaterialTheme.typography.labelMedium,
        color = Palette.Dim,
        fontWeight = FontWeight.SemiBold,
    )
}

@Composable
fun NoticeCard(title: String, body: String, action: String, onAction: () -> Unit) {
    Card(Modifier.fillMaxWidth(), colors = CardDefaults.cardColors(containerColor = Palette.Surface2, contentColor = Palette.Text), shape = RoundedCornerShape(16.dp)) {
        Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(title, style = MaterialTheme.typography.titleMedium)
            Text(body, color = Palette.Muted, style = MaterialTheme.typography.bodyMedium)
            Button(onClick = onAction) { Text(action) }
        }
    }
}

@Composable
fun InfoRow(label: String, value: String, mono: Boolean = false, valueColor: Color = Palette.Text) {
    Row {
        Text(label, Modifier.width(96.dp), color = Palette.Muted, style = MaterialTheme.typography.bodyMedium)
        Text(
            value,
            color = valueColor,
            style = MaterialTheme.typography.bodyMedium,
            fontFamily = if (mono) FontFamily.Monospace else FontFamily.Default,
        )
    }
}

@Composable
fun Dot(color: Color) {
    Box(Modifier.size(10.dp).clip(CircleShape).background(color))
}

private fun vbattColor(mv: Int?) = when {
    mv == null -> Palette.Muted
    mv < 11_800 -> Palette.Amber // engine off, or a weak battery
    else -> Palette.Green
}

@SuppressLint("MissingPermission")
private fun bondedDevices(adapter: BluetoothAdapter?): List<Dev> = try {
    adapter?.bondedDevices.orEmpty()
        .map { Dev(it.name ?: it.address, it.address, it.name?.let(VciCore::profileForName), bonded = true) }
        .sortedWith(compareBy({ it.profile == null }, { it.name.lowercase() }))
} catch (_: SecurityException) {
    emptyList()
}

@SuppressLint("MissingPermission")
private fun startDiscovery(adapter: BluetoothAdapter?) =
    try { adapter?.startDiscovery() == true } catch (_: SecurityException) { false }

@SuppressLint("MissingPermission")
private fun cancelDiscovery(adapter: BluetoothAdapter?) {
    try { adapter?.cancelDiscovery() } catch (_: SecurityException) {}
}
