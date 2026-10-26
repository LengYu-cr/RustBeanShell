package me.lengyu.rbsh.ui.theme

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

private val DarkColors = darkColorScheme(
    primary = Color(0xFF7FE7A3),
    onPrimary = Color(0xFF06210F),
    primaryContainer = Color(0xFF1E3A2A),
    onPrimaryContainer = Color(0xFFB9F5CC),
    secondary = Color(0xFF8AB4F8),
    onSecondary = Color(0xFF0B1B33),
    background = Color(0xFF0E1116),
    onBackground = Color(0xFFE6EAF2),
    surface = Color(0xFF151A21),
    onSurface = Color(0xFFE6EAF2),
    surfaceVariant = Color(0xFF1D232C),
    onSurfaceVariant = Color(0xFF9AA7B8),
    outline = Color(0xFF2B3340),
    outlineVariant = Color(0xFF232A34),
    error = Color(0xFFFF7B72),
    onError = Color(0xFF2A0B09),
)

@Composable
fun RustBeanShellTheme(content: @Composable () -> Unit) {
    MaterialTheme(colorScheme = DarkColors, content = content)
}
