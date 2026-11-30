package org.vcibridge.android.ui

import android.app.Application
import android.content.Intent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.vcibridge.android.App
import org.vcibridge.android.Link
import org.vcibridge.android.Settings

@Composable
fun LogScreen(modifier: Modifier) {
    val ctx = LocalContext.current
    val events by Link.events.collectAsStateWithLifecycle()
    var rpcTrace by remember { mutableStateOf(Settings.rpcTrace(ctx)) }

    LazyColumn(
        modifier.fillMaxSize(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        item {
            Card(Modifier.fillMaxWidth(), colors = CardDefaults.cardColors(containerColor = Palette.Surface, contentColor = Palette.Text), shape = RoundedCornerShape(16.dp)) {
                Column(Modifier.padding(horizontal = 20.dp, vertical = 12.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Column(Modifier.weight(1f)) {
                            Text("RPC trace", style = MaterialTheme.typography.bodyLarge)
                            Text(
                                "Log every frame to the driver log. Applies after the app restarts.",
                                color = Palette.Muted,
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                        Switch(checked = rpcTrace, onCheckedChange = {
                            rpcTrace = it
                            Settings.setRpcTrace(ctx, it)
                        })
                    }
                    Row {
                        TextButton(onClick = {
                            val driver = App.driverLog(ctx.applicationContext as Application)
                            val tail = if (driver.exists()) driver.readLines().takeLast(400).joinToString("\n") else "(empty)"
                            val text = "VCI Bridge events\n" + events.joinToString("\n") +
                                "\n\nDriver log (last 400 lines)\n" + tail
                            ctx.startActivity(
                                Intent.createChooser(
                                    Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, text),
                                    "Share log",
                                ),
                            )
                        }) { Text("Share") }
                        TextButton(onClick = Link::clearLog) { Text("Clear") }
                    }
                }
            }
        }
        item { SectionTitle("Events") }
        if (events.isEmpty()) item {
            Text("Nothing yet.", color = Palette.Muted, style = MaterialTheme.typography.bodyMedium)
        }
        items(events.asReversed()) { line ->
            Text(line, fontFamily = FontFamily.Monospace, fontSize = 11.sp, lineHeight = 15.sp, color = Palette.Muted)
        }
    }
}
