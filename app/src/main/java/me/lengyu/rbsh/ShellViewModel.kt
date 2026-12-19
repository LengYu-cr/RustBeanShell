package me.lengyu.rbsh

import android.app.Application
import android.content.Context
import android.os.SystemClock
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import me.lengyu.rbsh.engine.BshEngine
import me.lengyu.rbsh.engine.BshHost
import me.lengyu.rbsh.script.ScriptStore
import me.lengyu.rbsh.ui.theme.ThemeMode

/** 输出行的类型，决定颜色与样式。 */
enum class LineType { OUT, RESULT, ERROR, STATUS }

data class ConsoleLine(val type: LineType, val text: String)

data class ShellUiState(
    val scripts: List<String> = emptyList(),
    val currentName: String? = null,
    val editorText: String = "",
    val console: List<ConsoleLine> = emptyList(),
    val running: Boolean = false,
    /** 上一次运行是否出错（引擎缺失、异常或非 0 退出码）。 */
    val runFailed: Boolean = false,
    /** 运行已用毫秒数，运行中每 100ms 刷新。 */
    val elapsedMillis: Long = 0L,
    val themeMode: ThemeMode = ThemeMode.SYSTEM,
    /** 一次性提示，由界面以 Snackbar 展示后调用 consumeNotice 清除。 */
    val notice: String? = null,
)

class ShellViewModel(application: Application) : AndroidViewModel(application) {

    private val store = ScriptStore(application)
    private val _state = MutableStateFlow(ShellUiState())
    val state: StateFlow<ShellUiState> = _state.asStateFlow()

    /** print 输出里尚未换行的尾巴，等后续输出拼成整行再显示。 */
    private var pendingOut = StringBuilder()

    private val host = object : BshHost {
        override fun onOutput(text: String) = appendOutput(text)

        override fun onError(text: String) {
            _state.update { it.copy(runFailed = true) }
            appendChunk(LineType.ERROR, text)
        }

        override fun onResult(text: String) {
            if (text.isNotEmpty()) appendChunk(LineType.RESULT, text)
        }
    }

    /** 跨多次运行复用的解释器会话。 */
    private var engine: BshEngine? = null

    init {
        store.migrateLegacy()
        store.installSamples()
        val current = store.list().firstOrNull() ?: store.create("script-1")
        val prefs = application.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val theme = prefs.getString(KEY_THEME, null)
            ?.let { s -> ThemeMode.entries.firstOrNull { it.name == s } } ?: ThemeMode.SYSTEM
        _state.value = ShellUiState(
            scripts = scriptNames(),
            currentName = store.nameOf(current),
            editorText = store.read(current),
            themeMode = theme,
        )
    }

    override fun onCleared() {
        engine?.close()
        engine = null
        super.onCleared()
    }

    /** 清空当前会话里的变量与函数。 */
    fun resetSession() {
        if (_state.value.running) return
        engine?.close()
        engine = null
        appendLine(LineType.STATUS, "会话已重置")
        _state.update { it.copy(notice = "会话已重置，变量与函数已清空") }
    }

    fun onEditorChange(text: String) {
        _state.update { it.copy(editorText = text) }
    }

    fun selectScript(name: String) {
        val snapshot = _state.value
        if (snapshot.running || name == snapshot.currentName) return
        val file = store.find(name) ?: return
        persist(snapshot)
        _state.update {
            it.copy(
                currentName = store.nameOf(file),
                editorText = store.read(file),
                scripts = scriptNames(),
            )
        }
    }

    fun newScript(name: String) {
        if (_state.value.running) return
        val file = store.resolve(name) ?: return _notice("名称非法")
        if (file.exists()) return _notice("名称已存在")
        persist(_state.value)
        store.create(name)
        _state.update {
            it.copy(
                currentName = store.nameOf(file),
                editorText = "",
                scripts = scriptNames(),
            )
        }
        _notice("已创建 ${store.nameOf(file)}")
    }

    fun renameScript(oldName: String, newName: String) {
        if (_state.value.running || oldName == newName) return
        persist(_state.value)
        val result = store.rename(oldName, newName)
        result.fold(
            onSuccess = { file ->
                _state.update {
                    val isCurrent = it.currentName == oldName
                    it.copy(
                        currentName = if (isCurrent) store.nameOf(file) else it.currentName,
                        editorText = if (isCurrent) store.read(file) else it.editorText,
                        scripts = scriptNames(),
                    )
                }
                _notice("已重命名为 ${store.nameOf(file)}")
            },
            onFailure = { _notice(it.message ?: "重命名失败") },
        )
    }

    fun deleteScript(name: String) {
        if (_state.value.running) return
        if (!store.delete(name)) return _notice("删除失败")
        val remaining = store.list()
        val current = if (name == _state.value.currentName) {
            remaining.firstOrNull() ?: store.create("script-1")
        } else {
            store.find(_state.value.currentName ?: return) ?: remaining.firstOrNull()
        }
        _state.update {
            it.copy(
                currentName = current?.let { store.nameOf(it) },
                editorText = current?.let { store.read(it) } ?: "",
                scripts = scriptNames(),
            )
        }
        _notice("已删除 $name")
    }

    fun save() {
        val snapshot = _state.value
        val name = snapshot.currentName ?: return
        store.save(name, snapshot.editorText)
            .onSuccess {
                appendLine(LineType.STATUS, "已保存 $name")
                _notice("已保存 $name")
            }
            .onFailure { _notice("保存失败：${it.message}") }
        _state.update { it.copy(scripts = scriptNames()) }
    }

    fun clearConsole() {
        pendingOut.setLength(0)
        _state.update { it.copy(console = emptyList()) }
    }

    fun setThemeMode(mode: ThemeMode) {
        getApplication<Application>().getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit().putString(KEY_THEME, mode.name).apply()
        _state.update { it.copy(themeMode = mode) }
    }

    fun consumeNotice() {
        _state.update { it.copy(notice = null) }
    }

    fun run() {
        val snapshot = _state.value
        if (snapshot.running) return

        persist(snapshot)
        _state.update { it.copy(running = true, runFailed = false, elapsedMillis = 0L) }
        appendLine(LineType.STATUS, "开始运行 · ${snapshot.currentName ?: "script"}")

        if (!BshEngine.isAvailable()) {
            appendLine(LineType.ERROR, "Rust 引擎尚未构建：${BshEngine.loadError()}")
            appendLine(LineType.STATUS, "运行失败 · 请把 librbsh.so 放到 app/src/main/jniLibs/<abi>/")
            _state.update { it.copy(running = false, runFailed = true) }
            return
        }

        val source = snapshot.editorText
        viewModelScope.launch(Dispatchers.IO) {
            val startedAt = SystemClock.elapsedRealtime()
            val ticker = launch {
                while (isActive) {
                    _state.update { it.copy(elapsedMillis = SystemClock.elapsedRealtime() - startedAt) }
                    delay(100)
                }
            }
            var code = -1

            try {
                val e = engine ?: BshEngine.create(host).also { engine = it }
                if (e == null) {
                    _state.update { it.copy(runFailed = true) }
                    appendLine(LineType.ERROR, "初始化失败：nativeCreate 返回 0")
                } else {
                    // 传入文件路径与脚本根目录：声明了 package 的脚本可据此加载同包类型。
                    val path = snapshot.currentName?.let { store.resolve(it)?.absolutePath }
                    code = e.eval(source, path, store.root.absolutePath)
                }
            } catch (t: Throwable) {
                _state.update { it.copy(runFailed = true) }
                appendLine(LineType.ERROR, t.message ?: t.javaClass.name)
            } finally {
                ticker.cancel()
                val cost = SystemClock.elapsedRealtime() - startedAt
                val failed = code != 0 || _state.value.runFailed
                appendLine(
                    LineType.STATUS,
                    (if (failed) "运行失败" else "运行完成") + " · code=$code · ${cost}ms",
                )
                pendingOut.setLength(0)
                _state.update { it.copy(running = false, elapsedMillis = cost, runFailed = failed) }
            }
        }
    }

    private fun persist(snapshot: ShellUiState) {
        val name = snapshot.currentName ?: return
        store.save(name, snapshot.editorText)
    }

    private fun scriptNames(): List<String> = store.list().map { store.nameOf(it) }

    private fun _notice(message: String) {
        _state.update { it.copy(notice = message) }
    }

    private fun appendLine(type: LineType, text: String) {
        if (text.isEmpty()) return
        _state.update { it.copy(console = it.console + ConsoleLine(type, text)) }
    }

    /** 错误 / 结果按行拆分；若 stdout 还有未完成的半行，先补成整行保持顺序。 */
    private fun appendChunk(type: LineType, text: String) {
        synchronized(pendingOut) {
            flushPending()
            text.split('\n').forEach { appendLine(type, it.trimEnd('\r')) }
        }
    }

    /** print 输出按行拆分，末尾未换行的部分暂存到 pendingOut。 */
    private fun appendOutput(text: String) {
        if (text.isEmpty()) return
        synchronized(pendingOut) {
            pendingOut.append(text)
            var nl = pendingOut.indexOf('\n')
            while (nl >= 0) {
                appendLine(LineType.OUT, pendingOut.substring(0, nl).trimEnd('\r'))
                pendingOut.delete(0, nl + 1)
                nl = pendingOut.indexOf('\n')
            }
        }
    }

    private fun flushPending() {
        if (pendingOut.isEmpty()) return
        appendLine(LineType.OUT, pendingOut.toString().trimEnd('\r'))
        pendingOut.setLength(0)
    }

    private companion object {
        const val PREFS = "ui_prefs"
        const val KEY_THEME = "theme"
    }
}
