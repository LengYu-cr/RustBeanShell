package me.lengyu.rbsh

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import me.lengyu.rbsh.engine.BshHost
import me.lengyu.rbsh.engine.NativeBsh
import java.io.File
import java.util.concurrent.atomic.AtomicInteger

/**
 * 真机脚本自检：运行任意脚本文件，结果写 files/script_probe.txt
 * （外部私有目录同写一份，可直接 adb cat）。仅 debug / bench 源集。
 *
 * 触发：
 *   adb shell am broadcast -a me.lengyu.rbsh.SCRIPT_PROBE -p me.lengyu.rbsh --es path <脚本绝对路径>
 *
 * 脚本文件格式：
 *   //@case <名称>        用例起始；名称之后到下一个 //@case 之前是一个用例
 *   //@step              用例内分段：各段在同一会话上依次 eval（默认整段是一次 eval）
 *   //@expect <文本>     该步输出必须包含的文本，可重复
 *   //@expectNot <文本>  该步输出不得包含的文本，可重复
 *   //@expectErr <文本>  该步错误输出必须包含的文本，可重复
 *   //@code <n>          该步期望的返回码（默认 0）
 *   //@destroyAfter <ms> 用例开始后由另一线程延时销毁会话（测运行中销毁）
 * 文件里没有 //@case 时，整个文件作为一个用例。
 */
class ScriptProbe : BroadcastReceiver() {

    private class Step(
        val script: String,
        val expect: List<String>,
        val expectNot: List<String>,
        val expectErr: List<String>,
        val code: Int,
    )

    private class Case(val name: String, val steps: List<Step>, val destroyAfter: Long)

    override fun onReceive(context: Context, intent: Intent) {
        val pending = goAsync()
        Thread {
            val report = try {
                val path = intent.getStringExtra("path")
                if (path == null) "RESULT FAIL\nmissing --es path" else runFile(path)
            } catch (t: Throwable) {
                "RESULT FAIL\n${t.javaClass.name}: ${t.message}"
            }
            Log.i("rbsh", report)
            for (dir in listOfNotNull(context.getExternalFilesDir(null), context.filesDir)) {
                runCatching { File(dir, "script_probe.txt").writeText(report) }
            }
            pending.finish()
            Unit
        }.start()
    }

    private fun runFile(path: String): String {
        val text = File(path).readText()
        val cases = parse(text)
        val sb = StringBuilder()
        var passed = 0
        var failed = 0
        for (c in cases) {
            val started = System.nanoTime()
            val r = evalCase(c)
            if (r.first) passed++ else failed++
            sb.append(r.second)
            sb.appendLine("  elapsed=${(System.nanoTime() - started) / 1_000_000}ms")
        }
        sb.append("TOTAL ${if (failed == 0) "PASS" else "FAIL"} pass=$passed fail=$failed")
        return sb.toString()
    }

    /** 每个 step 上以 `//@xxx` 开头的指令行只对紧随其后的那一步生效。 */
    private fun parse(text: String): List<Case> {
        val cases = ArrayList<Case>()
        var name: String? = null
        val steps = ArrayList<Step>()
        val body = StringBuilder()
        val expect = ArrayList<String>()
        val expectNot = ArrayList<String>()
        val expectErr = ArrayList<String>()
        var code = 0
        var destroyAfter = 0L
        // `//@cr`：本步脚本的各行用裸 `\r` 结尾（验证裸回车的行号处理）
        var cr = false
        fun flushStep() {
            if (body.isNotEmpty()) {
                steps.add(Step(body.toString(), expect.toList(), expectNot.toList(), expectErr.toList(), code))
            }
            body.setLength(0)
            cr = false
            expect.clear()
            expectNot.clear()
            expectErr.clear()
            code = 0
        }
        fun flushCase() {
            flushStep()
            name?.let { cases.add(Case(it, steps.toList(), destroyAfter)) }
            steps.clear()
            destroyAfter = 0L
        }
        for (raw in text.lines()) {
            val line = raw.trim()
            when {
                line.startsWith("//@case ") -> {
                    flushCase()
                    name = line.removePrefix("//@case ").trim()
                }
                line == "//@step" -> flushStep()
                line.startsWith("//@expect ") -> expect.add(line.removePrefix("//@expect ").trim())
                line.startsWith("//@expectNot ") -> expectNot.add(line.removePrefix("//@expectNot ").trim())
                line.startsWith("//@expectErr ") -> expectErr.add(line.removePrefix("//@expectErr ").trim())
                line.startsWith("//@code ") -> code = line.removePrefix("//@code ").trim().toInt()
                line.startsWith("//@destroyAfter ") ->
                    destroyAfter = line.removePrefix("//@destroyAfter ").trim().toLong()
                // 指令行与空注释行不进入脚本
                line == "//@cr" -> cr = true
                line.startsWith("//@") -> Unit
                else -> if (cr) body.append(raw).append('\r') else body.appendLine(raw)
            }
        }
        flushCase()
        return cases
    }

    /** @return 是否通过，以及该用例的报告行。 */
    private fun evalCase(c: Case): Pair<Boolean, String> {
        val out = StringBuilder()
        val err = StringBuilder()
        val host = object : BshHost {
            override fun onOutput(text: String) {
                out.append(text)
            }

            override fun onError(text: String) {
                err.append(text)
            }

            override fun onResult(text: String) {
                out.append(text)
            }
        }
        // 直接走 NativeBsh：需要自行掌握句柄，才能在脚本运行途中销毁会话。
        val handle = NativeBsh.create(host)
        if (handle == 0L) return false to "CASE ${c.name} FAIL (engine unavailable)\n"
        var ok = true
        val sb = StringBuilder()
        try {
            if (c.destroyAfter > 0) {
                Thread({
                    try {
                        Thread.sleep(c.destroyAfter)
                        NativeBsh.destroy(handle)
                    } catch (_: InterruptedException) {
                    }
                }, "rbsh-probe-destroy").apply { isDaemon = true }.start()
            }
            c.steps.forEachIndexed { i, step ->
                out.setLength(0)
                err.setLength(0)
                val code = evalOnBigStack(handle, step.script)
                if (code == -1) err.append("eval rejected (session closed)")
                val stepOk = code == step.code &&
                    step.expect.all { out.contains(it) } &&
                    step.expectNot.none { out.contains(it) } &&
                    step.expectErr.all { err.contains(it) } &&
                    // 期望成功时不容许有任何错误输出
                    (step.code != 0 || step.expectErr.isNotEmpty() || err.isEmpty())
                if (!stepOk) ok = false
                sb.appendLine(
                    "  step${i + 1} ${if (stepOk) "ok" else "FAIL"} code=$code " +
                        "out=[${out.toString().trim()}] err=[${err.toString().trim()}]"
                )
            }
        } finally {
            NativeBsh.destroy(handle)
        }
        sb.insert(0, "CASE ${c.name} ${if (ok) "PASS" else "FAIL"}\n")
        return ok to sb.toString()
    }

    /** 在大栈线程上执行一次 eval（解释器深递归需要与正式引擎相同的栈配置）。 */
    private fun evalOnBigStack(handle: Long, script: String): Int {
        val code = AtomicInteger(-1)
        val thread = Thread(
            null,
            {
                code.set(
                    try {
                        NativeBsh.eval(handle, script)
                    } catch (t: Throwable) {
                        -1
                    }
                )
            },
            "rbsh-probe",
            16L * 1024 * 1024,
        )
        thread.start()
        thread.join()
        return code.get()
    }
}
