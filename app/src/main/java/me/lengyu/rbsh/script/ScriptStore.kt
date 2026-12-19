package me.lengyu.rbsh.script

import android.content.Context
import java.io.File

/**
 * 脚本以 .java 文件保存在应用私有目录 files/scripts 下，
 * 子目录对应 package：`package a.b;` 的文件放在 `a/b/Xxx.java`。
 * 首次启动时把 assets/samples 里的示例复制过来。
 */
class ScriptStore(context: Context) {

    private val assets = context.assets

    /** 脚本根目录：传给解释器，作为按包定位/加载同名文件的根。 */
    val root: File = File(context.filesDir, "scripts").apply { mkdirs() }

    /** 全部脚本文件，按相对路径排序。 */
    fun list(): List<File> = walk(root)
        .filter { it.isFile && it.name.endsWith(EXTENSION) }
        .sortedBy { nameOf(it).lowercase() }

    /** 脚本名：相对根目录的路径，`/` 分隔，含扩展名（如 `a/b/Foo.java`）。 */
    fun nameOf(file: File): String =
        file.absolutePath
            .removePrefix(root.absolutePath)
            .trimStart(File.separatorChar)
            .replace(File.separatorChar, '/')

    /** 按脚本名取根目录下的绝对路径；名字非法或越界时返回 null。 */
    fun resolve(name: String): File? {
        val rel = normalize(name)
        if (rel.isEmpty()) return null
        // 只用 canonical 路径做越界判断，返回的仍是 root 直下的普通 File：
        // canonical 可能把 `/data/user/0` 折叠成 `/data/data`，
        // 那样 nameOf() 就再也裁不出相对路径了。
        val base = runCatching { root.canonicalPath }.getOrNull() ?: return null
        val target = File(root, rel)
        val real = runCatching { target.canonicalPath }.getOrNull() ?: return null
        return if (real.startsWith(base + File.separator)) target else null
    }

    fun find(name: String): File? = resolve(name)?.takeIf { it.isFile }

    fun read(file: File): String = runCatching { file.readText() }.getOrDefault("")

    fun save(name: String, text: String): Result<Unit> = runCatching {
        val file = requireNotNull(resolve(name)) { "非法脚本名：$name" }
        file.parentFile?.mkdirs()
        file.writeText(text)
    }

    fun create(name: String): File {
        val file = resolve(name) ?: File(root, normalize(DEFAULT_NAME))
        if (!file.exists()) {
            file.parentFile?.mkdirs()
            file.writeText("")
        }
        return file
    }

    /** 重命名 / 移动脚本；目标已存在或名字非法时失败。 */
    fun rename(oldName: String, newName: String): Result<File> = runCatching {
        val source = requireNotNull(find(oldName)) { "脚本不存在：$oldName" }
        val target = requireNotNull(resolve(newName)) { "非法脚本名：$newName" }
        require(!target.exists() || target == source) { "名称已存在" }
        target.parentFile?.mkdirs()
        check(source.renameTo(target)) { "重命名失败" }
        pruneEmptyDirs(source.parentFile)
        target
    }

    fun delete(name: String): Boolean {
        val file = find(name) ?: return false
        val ok = file.delete()
        if (ok) pruneEmptyDirs(file.parentFile)
        return ok
    }

    /** 删除脚本后清掉空掉的包目录。 */
    private fun pruneEmptyDirs(dir: File?) {
        var d = dir
        while (d != null && d != root && d.listFiles()?.isEmpty() == true) {
            val parent = d.parentFile
            d.delete()
            d = parent
        }
    }

    /** 旧版本用 .bsh：升级后把根目录下的旧文件一次性改名，内容不动。 */
    fun migrateLegacy() {
        val olds = root.listFiles { f -> f.isFile && f.name.endsWith(LEGACY_EXTENSION) } ?: return
        for (old in olds) {
            val target = File(root, old.name.removeSuffix(LEGACY_EXTENSION) + EXTENSION)
            if (!target.exists()) runCatching { old.renameTo(target) }
        }
    }

    fun installSamples() {
        if (list().isNotEmpty()) return
        val sampleNames = runCatching { assets.list(SAMPLE_DIR) }.getOrNull().orEmpty()
        for (name in sampleNames) {
            if (!name.endsWith(EXTENSION)) continue
            runCatching {
                assets.open("$SAMPLE_DIR/$name").bufferedReader().use { reader ->
                    File(root, name).writeText(reader.readText())
                }
            }
        }
    }

    /** 规范化脚本名：`/` 分段，逐段替换非法字符，过滤空段与 `.`/`..`。 */
    private fun normalize(raw: String): String {
        val segs = raw.trim().replace('\\', '/').split('/')
            .map { it.replace(ILLEGAL, "_") }
            .filter { it.isNotEmpty() && it != "." && it != ".." }
        val base = segs.joinToString("/").ifEmpty { DEFAULT_NAME }
        return if (base.endsWith(EXTENSION)) base else base + EXTENSION
    }

    private fun walk(dir: File): List<File> =
        dir.listFiles()?.flatMap { if (it.isDirectory) walk(it) else listOf(it) } ?: emptyList()

    private companion object {
        const val EXTENSION = ".java"
        const val LEGACY_EXTENSION = ".bsh"
        const val SAMPLE_DIR = "samples"
        const val DEFAULT_NAME = "script"
        val ILLEGAL = Regex("""[:*?"<>|]""")
    }
}
