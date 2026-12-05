package me.lengyu.rbsh

import android.app.Application
import android.os.SystemClock
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import me.lengyu.rbsh.engine.BshEngine
import me.lengyu.rbsh.engine.BshHost
import me.lengyu.rbsh.script.ScriptStore

data class ShellUiState(
    val scripts: List<String> = emptyList(),
    val currentName: String? = null,
    val editorText: String = "",
    val console: String = "",
    val running: Boolean = false,
    val engineAvailable: Boolean = false,
    val engineMessage: String = "",
)

class ShellViewModel(application: Application) : AndroidViewModel(application) {

    private val store = ScriptStore(application)
    private val _state = MutableStateFlow(ShellUiState())
    val state: StateFlow<ShellUiState> = _state.asStateFlow()

    private val host = object : BshHost {
        override fun onOutput(text: String) = appendConsole(text)

        override fun onError(text: String) = appendConsole("\n[错误] $text\n")

        override fun onResult(text: String) {
            if (text.isNotEmpty()) appendConsole("$text\n")
        }
    }

    /** 跨多次运行复用的解释器会话。 */
    private var engine: BshEngine? = null

    init {
        store.migrateLegacy()
        store.installSamples()
        val current = store.list().firstOrNull() ?: store.create("script-1")
        val available = BshEngine.isAvailable()
        _state.value = ShellUiState(
            scripts = scriptNames(),
            currentName = store.nameOf(current),
            editorText = store.read(current),
            engineAvailable = available,
            engineMessage = if (available) {
                "Rust 引擎已加载 · 会话保留"
            } else {
                "Rust 引擎未构建（缺少 librbsh.so）"
            },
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
        appendConsole("\n[会话已重置]\n")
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
                console = it.console,
            )
        }
    }

    fun newScript(name: String) {
        if (_state.value.running) return
        persist(_state.value)
        val file = store.create(name)
        _state.update {
            it.copy(
                currentName = store.nameOf(file),
                editorText = store.read(file),
                scripts = scriptNames(),
            )
        }
    }

    fun save() {
        val snapshot = _state.value
        val name = snapshot.currentName ?: return
        store.save(name, snapshot.editorText)
            .onSuccess { appendConsole("\n[已保存] $name\n") }
            .onFailure { appendConsole("\n[保存失败] ${it.message}\n") }
        _state.update { it.copy(scripts = scriptNames()) }
    }

    fun clearConsole() {
        _state.update { it.copy(console = "") }
    }

    fun run() {
        val snapshot = _state.value
        if (snapshot.running) return

        persist(snapshot)
        if (!BshEngine.isAvailable()) {
            appendConsole(
                "\n[未运行] Rust 引擎尚未构建：${BshEngine.loadError()}\n" +
                    "后续把 librbsh.so 放到 app/src/main/jniLibs/<abi>/ 即可。\n",
            )
            return
        }

        _state.update { it.copy(running = true) }
        appendConsole("\n──── ${snapshot.currentName ?: "script"} ────\n")

        val source = snapshot.editorText
        viewModelScope.launch(Dispatchers.IO) {
            val startedAt = SystemClock.elapsedRealtime()
            var code = -1

            try {
                val e = engine ?: BshEngine.create(host).also { engine = it }
                if (e == null) {
                    appendConsole("[初始化失败] nativeCreate 返回 0\n")
                } else {
                    // 传入文件路径与脚本根目录：声明了 package 的脚本可据此加载同包类型。
                    val path = snapshot.currentName?.let { store.resolve(it)?.absolutePath }
                    code = e.eval(source, path, store.root.absolutePath)
                }
            } catch (t: Throwable) {
                appendConsole("[异常] ${t.message ?: t.javaClass.name}\n")
            } finally {
                val cost = SystemClock.elapsedRealtime() - startedAt
                appendConsole("[结束] code=$code, ${cost}ms\n")
                _state.update { it.copy(running = false) }
            }
        }
    }

    private fun persist(snapshot: ShellUiState) {
        val name = snapshot.currentName ?: return
        store.save(name, snapshot.editorText)
    }

    private fun scriptNames(): List<String> = store.list().map { store.nameOf(it) }

    private fun appendConsole(text: String) {
        if (text.isEmpty()) return
        _state.update { it.copy(console = it.console + text) }
    }
}
