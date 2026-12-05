package me.lengyu.rbsh.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import me.lengyu.rbsh.ShellUiState
import me.lengyu.rbsh.ShellViewModel

private val EngineOn = Color(0xFF7FE7A3)
private val EngineOff = Color(0xFFFFB86B)

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun BshShellScreen(viewModel: ShellViewModel) {
    val state by viewModel.state.collectAsState()
    var scriptMenuOpen by remember { mutableStateOf(false) }
    var showNewDialog by remember { mutableStateOf(false) }

    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            TopAppBar(
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.surface,
                ),
                title = {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Box(
                            Modifier
                                .size(8.dp)
                                .clip(CircleShape)
                                .background(if (state.engineAvailable) EngineOn else EngineOff),
                        )
                        Spacer(Modifier.width(8.dp))
                        Column {
                            Text(
                                "Rust BeanShell",
                                fontSize = 16.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            Text(
                                state.currentName ?: "未选择脚本",
                                fontSize = 11.sp,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                },
                actions = {
                    Box {
                        TextButton(onClick = { scriptMenuOpen = true }) {
                            Text("脚本", fontSize = 13.sp)
                        }
                        DropdownMenu(
                            expanded = scriptMenuOpen,
                            onDismissRequest = { scriptMenuOpen = false },
                        ) {
                            if (state.scripts.isEmpty()) {
                                DropdownMenuItem(
                                    text = { Text("暂无脚本") },
                                    onClick = { scriptMenuOpen = false },
                                )
                            } else {
                                state.scripts.forEach { name ->
                                    DropdownMenuItem(
                                        text = {
                                            Text(
                                                name,
                                                fontWeight = if (name == state.currentName) {
                                                    FontWeight.SemiBold
                                                } else {
                                                    FontWeight.Normal
                                                },
                                            )
                                        },
                                        onClick = {
                                            scriptMenuOpen = false
                                            viewModel.selectScript(name)
                                        },
                                    )
                                }
                            }
                        }
                    }
                    TextButton(
                        onClick = { showNewDialog = true },
                        enabled = !state.running,
                    ) {
                        Text("新建", fontSize = 13.sp)
                    }
                    TextButton(
                        onClick = viewModel::save,
                        enabled = !state.running,
                    ) {
                        Text("保存", fontSize = 13.sp)
                    }
                },
            )
        },
        bottomBar = { RunBar(state, viewModel) },
    ) { padding ->
        // 键盘弹出时折叠输出区，让编辑区独占键盘上方的空间，避免输出框被顶得上移。
        val imeVisible = WindowInsets.isImeVisible
        Column(
            Modifier
                .fillMaxSize()
                .padding(padding)
                .imePadding(),
        ) {
            EditorPane(
                state,
                viewModel,
                Modifier.weight(if (imeVisible) 1f else 0.56f),
            )
            if (!imeVisible) {
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                ConsolePane(state, viewModel, Modifier.weight(0.44f))
            }
        }
    }

    if (showNewDialog) {
        NewScriptDialog(
            defaultName = "script-${state.scripts.size + 1}",
            onDismiss = { showNewDialog = false },
            onConfirm = { name ->
                viewModel.newScript(name)
                showNewDialog = false
            },
        )
    }
}

@Composable
private fun EditorPane(
    state: ShellUiState,
    viewModel: ShellViewModel,
    modifier: Modifier,
) {
    val lines = if (state.editorText.isEmpty()) 1 else state.editorText.count { it == '\n' } + 1
    val shape = RoundedCornerShape(10.dp)

    Column(
        modifier
            .fillMaxWidth()
            .padding(horizontal = 12.dp, vertical = 8.dp),
    ) {
        Row(
            Modifier
                .fillMaxWidth()
                .padding(bottom = 6.dp),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Text(
                "编辑",
                fontSize = 12.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Text(
                "$lines 行 · ${state.editorText.length} 字符",
                fontSize = 12.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        BasicTextField(
            value = state.editorText,
            onValueChange = viewModel::onEditorChange,
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .clip(shape)
                .background(MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.35f))
                .border(1.dp, MaterialTheme.colorScheme.outline.copy(alpha = 0.6f), shape)
                .padding(12.dp),
            textStyle = TextStyle(
                fontFamily = FontFamily.Monospace,
                fontSize = 13.sp,
                lineHeight = 20.sp,
                color = MaterialTheme.colorScheme.onBackground,
            ),
            cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
            decorationBox = { innerTextField ->
                Box(Modifier.fillMaxSize()) {
                    if (state.editorText.isEmpty()) {
                        Text(
                            "// 在这里编写 BeanShell 脚本",
                            fontFamily = FontFamily.Monospace,
                            fontSize = 13.sp,
                            lineHeight = 20.sp,
                            color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                        )
                    }
                    innerTextField()
                }
            },
        )
    }
}

@Composable
private fun ConsolePane(
    state: ShellUiState,
    viewModel: ShellViewModel,
    modifier: Modifier,
) {
    val scrollState = rememberScrollState()
    val shape = RoundedCornerShape(10.dp)
    LaunchedEffect(state.console) {
        scrollState.scrollTo(Int.MAX_VALUE)
    }

    Column(
        modifier
            .fillMaxWidth()
            .padding(horizontal = 12.dp, vertical = 8.dp),
    ) {
        Row(
            Modifier
                .fillMaxWidth()
                .padding(bottom = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                "输出",
                fontSize = 12.sp,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.weight(1f))
            TextButton(
                onClick = viewModel::clearConsole,
                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 0.dp),
            ) {
                Text("清空", fontSize = 12.sp)
            }
        }
        Box(
            Modifier
                .fillMaxWidth()
                .weight(1f)
                .clip(shape)
                .background(MaterialTheme.colorScheme.surface)
                .border(1.dp, MaterialTheme.colorScheme.outline.copy(alpha = 0.5f), shape)
                .padding(12.dp),
        ) {
            if (state.console.isEmpty()) {
                Text(
                    "运行脚本后，print 输出会显示在这里",
                    fontFamily = FontFamily.Monospace,
                    fontSize = 12.sp,
                    color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f),
                )
            } else {
                SelectionContainer {
                    Text(
                        state.console,
                        modifier = Modifier
                            .fillMaxSize()
                            .verticalScroll(scrollState),
                        fontFamily = FontFamily.Monospace,
                        fontSize = 12.sp,
                        lineHeight = 18.sp,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
    }
}

@Composable
private fun RunBar(state: ShellUiState, viewModel: ShellViewModel) {
    Surface(
        color = MaterialTheme.colorScheme.surface,
        tonalElevation = 2.dp,
    ) {
        Row(
            Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .padding(horizontal = 14.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    if (state.running) "运行中…" else "就绪",
                    fontSize = 13.sp,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    state.engineMessage,
                    fontSize = 11.sp,
                    color = if (state.engineAvailable) EngineOn else EngineOff,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Spacer(Modifier.width(12.dp))
            TextButton(
                onClick = viewModel::resetSession,
                enabled = !state.running,
                modifier = Modifier.height(40.dp),
                shape = RoundedCornerShape(10.dp),
            ) {
                Text("重置", fontSize = 13.sp)
            }
            Spacer(Modifier.width(4.dp))
            Button(
                onClick = viewModel::run,
                enabled = !state.running,
                modifier = Modifier.height(40.dp),
                shape = RoundedCornerShape(10.dp),
            ) {
                Text(if (state.running) "执行中" else "运行")
            }
        }
    }
}

@Composable
private fun NewScriptDialog(
    defaultName: String,
    onDismiss: () -> Unit,
    onConfirm: (String) -> Unit,
) {
    var name by remember { mutableStateOf(defaultName) }

    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("新建脚本") },
        text = {
            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                label = { Text("文件名") },
                suffix = { Text(".java") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
        },
        confirmButton = {
            TextButton(
                onClick = { onConfirm(name) },
                enabled = name.isNotBlank(),
            ) {
                Text("创建")
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text("取消")
            }
        },
    )
}
