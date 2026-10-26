package me.lengyu.rbsh

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.lifecycle.viewmodel.compose.viewModel
import me.lengyu.rbsh.engine.JavaBridge
import me.lengyu.rbsh.ui.BshShellScreen
import me.lengyu.rbsh.ui.theme.RustBeanShellTheme

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        JavaBridge.attach(this)
        enableEdgeToEdge()
        setContent {
            RustBeanShellTheme {
                val viewModel: ShellViewModel = viewModel()
                BshShellScreen(viewModel)
            }
        }
    }
}
