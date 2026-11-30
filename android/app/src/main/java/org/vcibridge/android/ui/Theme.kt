package org.vcibridge.android.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

/** The desktop tray's palette (tray/src/theme.rs). Dark only. */
object Palette {
    val Bg = Color(0xFF0B0E13)
    val Chrome = Color(0xFF10141C)
    val Surface = Color(0xFF161C26)
    val Surface2 = Color(0xFF1F2735)
    val Hover = Color(0xFF283244)
    val Border = Color(0xFF283242)
    val BorderStrong = Color(0xFF3E4C63)
    val Text = Color(0xFFF2F5FA)
    val Muted = Color(0xFFA3B0C4)
    val Dim = Color(0xFF6E7B91)
    val Blue = Color(0xFF2B79F7)
    val BlueText = Color(0xFF7AB6FF)
    val Green = Color(0xFF34D399)
    val Amber = Color(0xFFFBBF24)
    val Red = Color(0xFFF87171)
    val Idle = Color(0xFF687588)
    val Teal = Color(0xFF5EEAD4)
}

private val Scheme = darkColorScheme(
    primary = Palette.Blue,
    onPrimary = Color.White,
    primaryContainer = Palette.Surface2,
    onPrimaryContainer = Palette.BlueText,
    secondary = Palette.Teal,
    onSecondary = Palette.Bg,
    secondaryContainer = Palette.Hover,
    onSecondaryContainer = Palette.Text,
    background = Palette.Bg,
    onBackground = Palette.Text,
    surface = Palette.Bg,
    onSurface = Palette.Text,
    surfaceVariant = Palette.Surface2,
    onSurfaceVariant = Palette.Muted,
    surfaceContainerLowest = Palette.Bg,
    surfaceContainerLow = Palette.Chrome,
    surfaceContainer = Palette.Chrome,
    surfaceContainerHigh = Palette.Surface,
    surfaceContainerHighest = Palette.Surface2,
    outline = Palette.BorderStrong,
    outlineVariant = Palette.Border,
    error = Palette.Red,
    onError = Palette.Bg,
)

@Composable
fun VciTheme(content: @Composable () -> Unit) {
    MaterialTheme(colorScheme = Scheme, content = content)
}
