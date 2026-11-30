package org.vcibridge.android.ui

import android.content.Intent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.vcibridge.android.Link
import org.vcibridge.android.Phase

@Composable
fun TestScreen(modifier: Modifier) {
    val ctx = LocalContext.current
    val link by Link.ui.collectAsStateWithLifecycle()
    val suite by Link.suite.collectAsStateWithLifecycle()
    var confirm by remember { mutableStateOf(false) }
    val list = rememberLazyListState()
    val connected = link.phase == Phase.Connected

    // Follow the output while the test runs.
    LaunchedEffect(suite.lines.size) {
        if (suite.running && suite.lines.isNotEmpty()) list.animateScrollToItem(list.layoutInfo.totalItemsCount - 1)
    }

    LazyColumn(
        modifier.fillMaxSize(),
        state = list,
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            Card(Modifier.fillMaxWidth(), colors = CardDefaults.cardColors(containerColor = Palette.Surface, contentColor = Palette.Text), shape = RoundedCornerShape(16.dp)) {
                Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text("Vehicle test", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
                    Text(
                        "The project's vehicle suite, the same one the desktop probe runs: CAN and ISO 15765 " +
                            "channels, the CDI3 ECU ID over KWP (07E0), ISO 9141 five-baud init and OBD-II " +
                            "PIDs. Reference car: Mercedes W211 E320 CDI. Takes about 30 seconds.",
                        color = Palette.Muted,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    if (suite.running) LinearProgressIndicator(Modifier.fillMaxWidth())
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(enabled = connected && !suite.running, onClick = { confirm = true }) {
                            Text(if (suite.running) "Running…" else "Run test")
                        }
                        if (suite.lines.isNotEmpty() && !suite.running) {
                            TextButton(onClick = {
                                val text = "VCI Bridge vehicle test (${link.dev?.name}, ${link.firmware})\n\n" +
                                    suite.lines.joinToString("\n")
                                ctx.startActivity(
                                    Intent.createChooser(
                                        Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, text),
                                        "Share test output",
                                    ),
                                )
                            }) { Text("Share") }
                        }
                    }
                    if (!connected) {
                        Text("Connect an adapter first.", color = Palette.Amber, style = MaterialTheme.typography.bodyMedium)
                    }
                }
            }
        }

        if (suite.checks.isNotEmpty()) item {
            val pass = suite.checks.all { it.second }
            Card(Modifier.fillMaxWidth(), colors = CardDefaults.cardColors(containerColor = Palette.Surface, contentColor = Palette.Text), shape = RoundedCornerShape(16.dp)) {
                Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Dot(if (pass) Palette.Green else Palette.Red)
                        Spacer(Modifier.width(10.dp))
                        Text(
                            if (pass) "PASS" else "FAIL",
                            style = MaterialTheme.typography.titleMedium,
                            fontWeight = FontWeight.Bold,
                            color = if (pass) Palette.Green else Palette.Red,
                        )
                    }
                    suite.checks.forEach { (name, ok) ->
                        Row {
                            Text(if (ok) "✓" else "✗", Modifier.width(24.dp), color = if (ok) Palette.Green else Palette.Red)
                            Text(name, style = MaterialTheme.typography.bodyMedium)
                        }
                    }
                    if (!pass) {
                        Text(
                            "Is the ignition on and the engine running? The ECUs only answer with the ignition on.",
                            color = Palette.Muted,
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }
        }

        if (suite.lines.isNotEmpty()) item { SectionTitle("Output") }
        itemsIndexed(suite.lines) { _, line ->
            Text(
                line,
                fontFamily = FontFamily.Monospace,
                fontSize = 11.sp,
                lineHeight = 15.sp,
                color = when {
                    "=>" in line -> Palette.Teal
                    "no reply" in line || "failed" in line -> Palette.Amber
                    else -> Palette.Muted
                },
            )
        }
    }

    // AGENTS.md hard rule 4: confirm the car's state before judging ECU silence.
    if (confirm) {
        AlertDialog(
            onDismissRequest = { confirm = false },
            title = { Text("Is the car ready?") },
            text = {
                Text("Ignition on and engine running? The test reads engine RPM; with the ignition off the ECUs don't answer.")
            },
            confirmButton = {
                Button(onClick = {
                    confirm = false
                    Link.runSuite()
                }) { Text("Run") }
            },
            dismissButton = { TextButton(onClick = { confirm = false }) { Text("Cancel") } },
            containerColor = Palette.Surface2,
        )
    }
}
