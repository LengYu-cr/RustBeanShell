package me.lengyu.rbsh.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.PlatformTextStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.LineHeightStyle
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.zIndex
import kotlinx.coroutines.launch
import me.lengyu.rbsh.ConsoleLine
import me.lengyu.rbsh.LineType
import me.lengyu.rbsh.ShellUiState
import me.lengyu.rbsh.ShellViewModel
import me.lengyu.rbsh.ui.theme.ThemeMode
import me.lengyu.rbsh.ui.theme.stringLiteralColor

private sealed interface AppDialog {
    data object New : AppDialog
    data object Theme : AppDialog
    data class Rename(val name: String) : AppDialog
    data class Delete(val name: String) : AppDialog
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun BshShellScreen(viewModel: ShellViewModel) {
    val state by viewModel.state.collectAsState()
    val snackbar = remember { SnackbarHostState() }
    val scope = rememberCoroutineScope()
    var menuOpen by remember { mutableStateOf(false) }
    var showSheet by rememberSaveable { mutableStateOf(false) }
    var dialog by remember { mutableStateOf<AppDialog?>(null) }

    LaunchedEffect(state.notice) {
        val message = state.notice ?: return@LaunchedEffect
        snackbar.showSnackbar(message)
        viewModel.consumeNotice()
    }

    Scaffold(
        // 整体让位给键盘，运行栏才能保持在键盘上方
        modifier = Modifier.imePadding(),
        containerColor = MaterialTheme.colorScheme.surface,
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            TopBar(
                title = state.currentName ?: "未选择脚本",
                onTitleClick = { showSheet = true },
                menuOpen = menuOpen,
                onMenuOpenChange = { menuOpen = it },
                onSave = viewModel::save,
                onReset = viewModel::resetSession,
                onSettings = { dialog = AppDialog.Theme },
            )
        },
        bottomBar = { RunBar(state, viewModel) },
    ) { padding ->
        Column(
            Modifier
                .fillMaxSize()
                .padding(padding),
        ) {
            EditorPane(state, viewModel, Modifier.weight(1f))
            OutputPanel(
                lines = state.console,
                running = state.running,
                modifier = Modifier.fillMaxWidth(),
                onClear = viewModel::clearConsole,
                onCopied = { count ->
                    scope.launch { snackbar.showSnackbar("已复制 $count 行输出") }
                },
                onNothingToCopy = { scope.launch { snackbar.showSnackbar("没有可复制的输出") } },
            )
        }
    }

    if (showSheet) {
        ScriptSheet(
            state = state,
            onDismiss = { showSheet = false },
            onSelect = { viewModel.selectScript(it); showSheet = false },
            onNew = { showSheet = false; dialog = AppDialog.New },
            onRename = { showSheet = false; dialog = AppDialog.Rename(it) },
            onDelete = { showSheet = false; dialog = AppDialog.Delete(it) },
        )
    }

    when (val d = dialog) {
        AppDialog.New -> NameDialog(
            title = "新建脚本",
            initial = "script-${state.scripts.size + 1}",
            onDismiss = { dialog = null },
            onConfirm = { viewModel.newScript(it); dialog = null },
        )
        is AppDialog.Rename -> NameDialog(
            title = "重命名脚本",
            initial = d.name,
            onDismiss = { dialog = null },
            onConfirm = { viewModel.renameScript(d.name, it); dialog = null },
        )
        is AppDialog.Delete -> AppDialogScaffold(
            title = "删除脚本？",
            onDismiss = { dialog = null },
        ) {
            Text(
                "“${d.name}”将被永久删除，无法恢复。",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(24.dp))
            DialogActions {
                TextButton(onClick = { dialog = null }) { Text("取消") }
                TextButton(onClick = { viewModel.deleteScript(d.name); dialog = null }) {
                    Text("删除", color = MaterialTheme.colorScheme.error)
                }
            }
        }
        AppDialog.Theme -> AppDialogScaffold(title = "主题", onDismiss = { dialog = null }) {
            RadioRow(state.themeMode == ThemeMode.SYSTEM, "跟随系统") { viewModel.setThemeMode(ThemeMode.SYSTEM) }
            RadioRow(state.themeMode == ThemeMode.LIGHT, "浅色") { viewModel.setThemeMode(ThemeMode.LIGHT) }
            RadioRow(state.themeMode == ThemeMode.DARK, "深色") { viewModel.setThemeMode(ThemeMode.DARK) }
            Spacer(Modifier.height(16.dp))
            DialogActions { TextButton(onClick = { dialog = null }) { Text("关闭") } }
        }
        null -> Unit
    }
}

@Composable
private fun TopBar(
    title: String,
    onTitleClick: () -> Unit,
    menuOpen: Boolean,
    onMenuOpenChange: (Boolean) -> Unit,
    onSave: () -> Unit,
    onReset: () -> Unit,
    onSettings: () -> Unit,
) {
    val onSurfaceVariant = MaterialTheme.colorScheme.onSurfaceVariant
    Row(
        Modifier
            .fillMaxWidth()
            .height(64.dp)
            .statusBarsPadding()
            .padding(horizontal = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Row(
            Modifier
                .clip(CircleShape)
                .clickable(onClick = onTitleClick)
                .height(48.dp)
                .padding(horizontal = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                title,
                style = MaterialTheme.typography.titleLarge,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f, fill = false),
            )
            Icon(RbshIcons.ArrowDropDown, contentDescription = null, tint = onSurfaceVariant)
        }
        Spacer(Modifier.weight(1f))
        Box {
            IconButton(onClick = { onMenuOpenChange(true) }) {
                Icon(RbshIcons.MoreVert, contentDescription = "更多选项", tint = onSurfaceVariant)
            }
            DropdownMenu(expanded = menuOpen, onDismissRequest = { onMenuOpenChange(false) }) {
                DropdownMenuItem(
                    text = { Text("保存脚本") },
                    leadingIcon = { Icon(RbshIcons.Save, null, tint = onSurfaceVariant) },
                    onClick = { onMenuOpenChange(false); onSave() },
                )
                DropdownMenuItem(
                    text = { Text("重置会话") },
                    leadingIcon = { Icon(RbshIcons.Sync, null, tint = onSurfaceVariant) },
                    onClick = { onMenuOpenChange(false); onReset() },
                )
                DropdownMenuItem(
                    text = { Text("设置") },
                    leadingIcon = { Icon(RbshIcons.Settings, null, tint = onSurfaceVariant) },
                    onClick = { onMenuOpenChange(false); onSettings() },
                )
            }
        }
    }
}

/** 编辑器：行号列固定在左侧，正文不折行，可横向 + 纵向滚动。 */
@Composable
private fun EditorPane(state: ShellUiState, viewModel: ShellViewModel, modifier: Modifier) {
    val text = state.editorText
    val colors = MaterialTheme.colorScheme
    val hScroll = rememberScrollState()
    val vScroll = rememberScrollState()
    var viewportHeight by remember { mutableIntStateOf(0) }
    val lineCount = if (text.isEmpty()) 1 else text.count { it == '\n' } + 1
    val gutterText = remember(lineCount) { (1..lineCount).joinToString("\n") }
    val stringColor = stringLiteralColor
    val highlight = remember(colors, stringColor) {
        HighlightTransformation(colors.primary, stringColor, colors.onSurfaceVariant)
    }
    val bodyStyle = EditorTextStyle.copy(color = colors.onSurface)

    Box(
        modifier
            .fillMaxWidth()
            .onSizeChanged { viewportHeight = it.height }
            .horizontalScroll(hScroll)
            .verticalScroll(vScroll),
    ) {
        // 至少撑满可视高度，点空白处也能定位光标
        Row(Modifier.heightIn(min = with(LocalDensity.current) { viewportHeight.toDp() })) {
            Text(
                gutterText,
                style = bodyStyle.copy(color = colors.outline),
                textAlign = TextAlign.End,
                modifier = Modifier
                    // 随横向滚动反向偏移，行号始终停在左侧
                    .offset { IntOffset(hScroll.value, 0) }
                    .zIndex(1f)
                    .background(colors.surface)
                    .padding(start = 12.dp, end = 8.dp),
            )
            BasicTextField(
                value = text,
                onValueChange = viewModel::onEditorChange,
                modifier = Modifier.padding(start = 16.dp, end = 48.dp),
                textStyle = bodyStyle,
                cursorBrush = SolidColor(colors.primary),
                singleLine = false,
                maxLines = Int.MAX_VALUE,
                visualTransformation = highlight,
                decorationBox = { innerTextField ->
                    Box {
                        if (text.isEmpty()) {
                            Text(
                                "// 在这里编写 BeanShell 脚本",
                                style = bodyStyle.copy(color = colors.onSurfaceVariant),
                            )
                        }
                        innerTextField()
                    }
                },
            )
        }
    }
}

private val EditorTextStyle = TextStyle(
    fontFamily = FontFamily.Monospace,
    fontSize = 14.sp,
    lineHeight = 22.sp,
    platformStyle = PlatformTextStyle(includeFontPadding = false),
    lineHeightStyle = LineHeightStyle(LineHeightStyle.Alignment.Center, LineHeightStyle.Trim.None),
)

private val ConsoleTextStyle = TextStyle(
    fontFamily = FontFamily.Monospace,
    fontSize = 13.sp,
    lineHeight = 20.sp,
    platformStyle = PlatformTextStyle(includeFontPadding = false),
)

/** 输出面板：顶部 20dp 拖动条调高度；键盘弹出时固定为一行高。 */
@OptIn(androidx.compose.foundation.layout.ExperimentalLayoutApi::class)
@Composable
private fun OutputPanel(
    lines: List<ConsoleLine>,
    running: Boolean,
    modifier: Modifier,
    onClear: () -> Unit,
    onCopied: (Int) -> Unit,
    onNothingToCopy: () -> Unit,
) {
    var panelHeight by rememberSaveable { mutableFloatStateOf(200f) }
    val density = LocalDensity.current.density
    val imeVisible = WindowInsets.isImeVisible
    val height = if (imeVisible) 76.dp else panelHeight.dp
    val clipboard = LocalClipboardManager.current
    val scroll = rememberScrollState()
    val onSurfaceVariant = MaterialTheme.colorScheme.onSurfaceVariant

    LaunchedEffect(running) { if (running) panelHeight = 200f }
    LaunchedEffect(lines.size, height) { scroll.scrollTo(scroll.maxValue) }

    Column(modifier.height(height).background(MaterialTheme.colorScheme.surfaceContainerLow)) {
        Box(
            Modifier
                .fillMaxWidth()
                .height(20.dp)
                .pointerInput(Unit) {
                    detectDragGestures { change, dragAmount ->
                        change.consume()
                        panelHeight = (panelHeight - dragAmount.y / density).coerceIn(76f, 320f)
                    }
                }
                .semantics { contentDescription = "拖动调整输出面板高度" },
            contentAlignment = Alignment.Center,
        ) {
            Box(Modifier.size(32.dp, 4.dp).clip(CircleShape).background(MaterialTheme.colorScheme.outline))
        }
        Row(
            Modifier
                .fillMaxWidth()
                .height(44.dp)
                .padding(start = 16.dp, end = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text("输出", style = MaterialTheme.typography.titleSmall)
            if (lines.isNotEmpty()) {
                Spacer(Modifier.width(8.dp))
                Text("${lines.size} 行", style = MaterialTheme.typography.bodySmall, color = onSurfaceVariant)
            }
            Spacer(Modifier.weight(1f))
            SmallIconButton(onClick = {
                if (lines.isEmpty()) {
                    onNothingToCopy()
                } else {
                    clipboard.setText(AnnotatedString(lines.joinToString("\n") { it.text }))
                    onCopied(lines.size)
                }
            }, description = "复制全部输出") {
                Icon(RbshIcons.ContentCopy, null, Modifier.size(20.dp), tint = onSurfaceVariant)
            }
            SmallIconButton(onClick = onClear, description = "清空输出") {
                Icon(RbshIcons.Delete, null, Modifier.size(20.dp), tint = onSurfaceVariant)
            }
        }
        Box(Modifier.fillMaxSize()) {
            Column(
                Modifier
                    .fillMaxSize()
                    .verticalScroll(scroll)
                    .padding(horizontal = 16.dp),
            ) {
                if (lines.isEmpty()) {
                    Text(
                        "运行脚本后，输出会显示在这里",
                        style = MaterialTheme.typography.bodyMedium,
                        color = onSurfaceVariant,
                        modifier = Modifier.padding(top = 4.dp),
                    )
                } else {
                    SelectionContainer {
                        Column {
                            lines.forEach { ConsoleLineText(it) }
                        }
                    }
                }
                Spacer(Modifier.height(12.dp))
            }
        }
    }
}

@Composable
private fun ConsoleLineText(line: ConsoleLine) {
    val colors = MaterialTheme.colorScheme
    when (line.type) {
        LineType.OUT -> Text(line.text, style = ConsoleTextStyle.copy(color = colors.onSurface))
        LineType.RESULT -> Text(line.text, style = ConsoleTextStyle.copy(color = colors.onSurfaceVariant))
        LineType.ERROR -> Text(
            "✕ ${line.text}",
            style = ConsoleTextStyle.copy(color = colors.error),
            modifier = Modifier.padding(vertical = 2.dp),
        )
        LineType.STATUS -> Text(
            line.text,
            style = MaterialTheme.typography.labelMedium.copy(color = colors.onSurfaceVariant),
            modifier = Modifier.padding(vertical = 2.dp),
        )
    }
}

@Composable
private fun SmallIconButton(onClick: () -> Unit, description: String, content: @Composable () -> Unit) {
    IconButton(onClick = onClick, modifier = Modifier.size(40.dp).semantics { contentDescription = description }) {
        content()
    }
}

@OptIn(androidx.compose.foundation.layout.ExperimentalLayoutApi::class)
@Composable
private fun RunBar(state: ShellUiState, viewModel: ShellViewModel) {
    val colors = MaterialTheme.colorScheme
    val lineCount = if (state.editorText.isEmpty()) 1 else state.editorText.count { it == '\n' } + 1
    val title = when {
        state.running -> "运行中"
        state.runFailed -> "出错"
        else -> "就绪"
    }
    Surface(color = colors.surfaceContainer) {
        Row(
            Modifier
                .fillMaxWidth()
                .then(if (WindowInsets.isImeVisible) Modifier else Modifier.navigationBarsPadding())
                .height(80.dp)
                .padding(horizontal = 16.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (state.running) {
                CircularProgressIndicator(
                    modifier = Modifier.size(16.dp),
                    strokeWidth = 2.dp,
                    color = colors.primary,
                    trackColor = Color.Transparent,
                )
            } else {
                Box(Modifier.size(10.dp).clip(CircleShape).background(colors.primary))
            }
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f)) {
                Text(title, style = MaterialTheme.typography.titleSmall)
                Text(
                    "${state.currentName ?: "未选择脚本"} · $lineCount 行 · ${state.editorText.length} 字符",
                    style = MaterialTheme.typography.bodySmall,
                    color = colors.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            IconButton(
                onClick = viewModel::resetSession,
                enabled = !state.running,
                modifier = Modifier.size(40.dp),
            ) {
                Icon(RbshIcons.Sync, contentDescription = "重置会话", tint = colors.onSurfaceVariant)
            }
            Spacer(Modifier.width(8.dp))
            Button(
                onClick = viewModel::run,
                enabled = !state.running,
                shape = ButtonDefaults.shape,
                contentPadding = PaddingValues(horizontal = 24.dp, vertical = 8.dp),
            ) {
                if (state.running) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(18.dp),
                        strokeWidth = 2.dp,
                        color = colors.onPrimary,
                        trackColor = Color.Transparent,
                    )
                    Spacer(Modifier.width(8.dp))
                    Text("%.1f s".format(state.elapsedMillis / 1000f))
                } else {
                    Icon(RbshIcons.Play, null, Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("运行")
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ScriptSheet(
    state: ShellUiState,
    onDismiss: () -> Unit,
    onSelect: (String) -> Unit,
    onNew: () -> Unit,
    onRename: (String) -> Unit,
    onDelete: (String) -> Unit,
) {
    val sheetState = rememberModalBottomSheetState()
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
        shape = RoundedCornerShape(topStart = 28.dp, topEnd = 28.dp),
    ) {
        Text(
            "脚本",
            style = MaterialTheme.typography.titleLarge,
            modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp),
        )
        state.scripts.forEach { name ->
            ScriptRow(
                name = name,
                current = name == state.currentName,
                onClick = { onSelect(name) },
                onRename = { onRename(name) },
                onDelete = { onDelete(name) },
            )
        }
        HorizontalDivider(Modifier.padding(horizontal = 16.dp), color = MaterialTheme.colorScheme.outlineVariant)
        ScriptRow(
            name = "新建脚本",
            current = false,
            lead = { Icon(RbshIcons.Add, null, tint = MaterialTheme.colorScheme.onSurfaceVariant) },
            onClick = onNew,
            onRename = null,
            onDelete = null,
        )
    }
}

@Composable
private fun ScriptRow(
    name: String,
    current: Boolean,
    onClick: () -> Unit,
    onRename: (() -> Unit)?,
    onDelete: (() -> Unit)?,
    lead: @Composable () -> Unit = {
        Icon(RbshIcons.Description, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
    },
) {
    Row(
        Modifier
            .fillMaxWidth()
            .padding(horizontal = 8.dp)
            .clip(RoundedCornerShape(28.dp))
            .background(if (current) MaterialTheme.colorScheme.secondaryContainer else Color.Transparent)
            .clickable(onClick = onClick)
            .height(56.dp)
            .padding(start = 8.dp, end = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.size(24.dp)) { lead() }
        Spacer(Modifier.width(16.dp))
        Text(
            name,
            style = MaterialTheme.typography.bodyLarge,
            color = if (current) MaterialTheme.colorScheme.onSecondaryContainer else Color.Unspecified,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )
        if (current) {
            Icon(RbshIcons.Check, null, tint = MaterialTheme.colorScheme.primary)
        }
        if (onRename != null) {
            SmallIconButton(onClick = onRename, description = "重命名 $name") {
                Icon(RbshIcons.Edit, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        if (onDelete != null) {
            SmallIconButton(onClick = onDelete, description = "删除 $name") {
                Icon(RbshIcons.Delete, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
}

@Composable
private fun AppDialogScaffold(
    title: String,
    onDismiss: () -> Unit,
    content: @Composable ColumnScope.() -> Unit,
) {
    Dialog(onDismissRequest = onDismiss) {
        Surface(
            shape = RoundedCornerShape(28.dp),
            color = MaterialTheme.colorScheme.surfaceContainerHigh,
        ) {
            Column(Modifier.padding(24.dp)) {
                Box(Modifier.fillMaxWidth()) {
                    Text(
                        title,
                        style = MaterialTheme.typography.headlineSmall,
                        modifier = Modifier.padding(end = 40.dp),
                    )
                    IconButton(
                        onClick = onDismiss,
                        modifier = Modifier.size(40.dp).offset(x = 16.dp, y = (-16).dp).align(Alignment.TopEnd),
                    ) {
                        Icon(RbshIcons.Close, contentDescription = "关闭", tint = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
                Spacer(Modifier.height(16.dp))
                content()
            }
        }
    }
}

@Composable
private fun DialogActions(content: @Composable () -> Unit) {
    Row(Modifier.fillMaxWidth(), horizontalArrangement = androidx.compose.foundation.layout.Arrangement.End) {
        content()
    }
}

@Composable
private fun NameDialog(title: String, initial: String, onDismiss: () -> Unit, onConfirm: (String) -> Unit) {
    var name by remember { mutableStateOf(initial) }
    AppDialogScaffold(title = title, onDismiss = onDismiss) {
        OutlinedTextField(
            value = name,
            onValueChange = { name = it },
            label = { Text("脚本名称") },
            suffix = { Text(".java") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )
        Spacer(Modifier.height(24.dp))
        DialogActions {
            TextButton(onClick = onDismiss) { Text("取消") }
            Spacer(Modifier.width(8.dp))
            TextButton(
                onClick = { onConfirm(name.trim()) },
                enabled = name.isNotBlank(),
            ) { Text("确定") }
        }
    }
}

@Composable
private fun RadioRow(selected: Boolean, label: String, onClick: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    Row(
        Modifier
            .fillMaxWidth()
            .height(48.dp)
            .clip(CircleShape)
            .clickable(onClick = onClick)
            .padding(horizontal = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(
            Modifier
                .size(20.dp)
                .border(2.dp, if (selected) colors.primary else colors.onSurfaceVariant, CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            if (selected) {
                Box(Modifier.size(10.dp).clip(CircleShape).background(colors.primary))
            }
        }
        Spacer(Modifier.width(12.dp))
        Text(label, style = MaterialTheme.typography.bodyLarge, color = if (selected) colors.primary else colors.onSurface)
    }
}
