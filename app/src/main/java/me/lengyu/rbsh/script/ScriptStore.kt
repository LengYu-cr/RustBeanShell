package me.lengyu.rbsh.script

import android.content.Context
import java.io.File

/**
 * 脚本以 .bsh 文件保存在应用私有目录 files/scripts 下，
 * 首次启动时把 assets/samples 里的示例复制过来。
 */
class ScriptStore(context: Context) {

    private val assets = context.assets
    private val dir = File(context.filesDir, "scripts").apply { mkdirs() }

    fun list(): List<File> =
        dir.listFiles { file -> file.isFile && file.name.endsWith(EXTENSION) }
            ?.sortedBy { it.name.lowercase() }
            ?: emptyList()

    fun find(name: String): File? = list().firstOrNull { it.name == name }

    fun read(file: File): String = runCatching { file.readText() }.getOrDefault("")

    fun save(name: String, text: String): Result<Unit> = runCatching {
        File(dir, normalize(name)).writeText(text)
    }

    fun create(name: String): File {
        val file = File(dir, normalize(name))
        if (!file.exists()) file.writeText("")
        return file
    }

    fun installSamples() {
        if (list().isNotEmpty()) return
        val sampleNames = runCatching { assets.list(SAMPLE_DIR) }.getOrNull().orEmpty()
        for (name in sampleNames) {
            if (!name.endsWith(EXTENSION)) continue
            runCatching {
                assets.open("$SAMPLE_DIR/$name").bufferedReader().use { reader ->
                    File(dir, name).writeText(reader.readText())
                }
            }
        }
    }

    private fun normalize(raw: String): String {
        val base = raw.trim()
            .ifEmpty { "script" }
            .replace(Regex("""[\\/:*?"<>|]"""), "_")
        return if (base.endsWith(EXTENSION)) base else base + EXTENSION
    }

    private companion object {
        const val EXTENSION = ".bsh"
        const val SAMPLE_DIR = "samples"
    }
}
