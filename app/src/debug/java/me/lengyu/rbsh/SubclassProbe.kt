package me.lengyu.rbsh

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import dalvik.system.DexClassLoader
import me.lengyu.rbsh.engine.BshEngine
import me.lengyu.rbsh.engine.BshHost
import me.lengyu.rbsh.engine.JavaBridge
import java.io.File
import java.util.Comparator

/**
 * 真机自检：匿名继承 Java 类（P0 用例 1/2/3 + P1 用例 4/8）、
 * `getInterface` 回调（bug 报告 Bug 1）以及宿主 ClassLoader 通道（Bug 3）。
 *
 * 触发：adb shell am broadcast -a me.lengyu.rbsh.SUBCLASS_PROBE -p me.lengyu.rbsh
 * 结果：files/subclass_probe.txt（外部私有目录同写一份）与 logcat（tag=rbsh）
 *
 * Bug 3 / 通道段需要 `bridge.dex`，放在外部私有目录（见 README 的推送命令）：
 *   qedge.bridge.Bridge —— 空接口，`void run()`
 *   qedge.bridge.Base   —— 抽象类，`abstract void tick()` + `String name()`
 */
class SubclassProbe : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent) {
        val pending = goAsync()
        Thread {
            val report = try {
                runCases() + "\n" + runBridgeCases(context) + "\n" + runCallbackCase() +
                    "\n" + runDestroyWhileBlockedCase() + "\n" + runSyncDeadlockCase() + "\n" + runFixL3Case() + "\n" + runFixRound2Cases(context.filesDir)
            } catch (t: Throwable) {
                "RESULT FAIL\n${t.javaClass.name}: ${t.message}"
            }
            android.util.Log.i("rbsh", report)
            for (dir in listOfNotNull(context.getExternalFilesDir(null), context.filesDir)) {
                runCatching { File(dir, "subclass_probe.txt").writeText(report) }
            }
            pending.finish()
        }.start()
    }

    /** 单个脚本用例的执行结果。 */
    private class Run(val code: Int, val out: String, val err: String)

    private fun evalCase(
        script: String,
        before: ((BshEngine) -> Unit)? = null,
        second: String? = null,
        invoke: String? = null,
    ): Run {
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
        val engine = BshEngine.create(host) ?: return Run(-1, "", "engine unavailable")
        val code = try {
            before?.invoke(engine)
            var c = engine.eval(script)
            // 同一会话里的第二轮 eval：验证注册表跨 eval 存活（B-1）。
            if (second != null && c == 0) c = engine.eval(second)
            // 宿主直接调顶层函数（插件菜单「重跑」）：验证 this_stack 被补上。
            if (invoke != null && c == 0) {
                try {
                    engine.callFunction(invoke)
                } catch (t: Throwable) {
                    err.append(t.message ?: t.javaClass.name)
                    c = 1
                }
            }
            c
        } finally {
            engine.close()
        }
        return Run(code, out.toString(), err.toString())
    }

    private fun runCases(): String {
        val sb = StringBuilder()
        var passed = 0
        for (case in CASES) {
            val r = evalCase(case.script, before = case.setup, second = case.second, invoke = case.invoke)
            val ok = if (case.expectErr == null) {
                r.code == 0 && case.markers.all { r.out.contains(it) } && r.err.isEmpty()
            } else {
                // 期望失败：错误文本要对上，且闭包体不能被执行（否则就是又劫持了）
                r.code != 0 &&
                    r.err.contains(case.expectErr) &&
                    case.markers.all { r.out.contains(it) } &&
                    !r.out.contains("HIJACKED")
            }
            if (ok) passed++
            sb.appendLine("${case.name} code=${r.code} ok=$ok out=[${r.out.trim()}] err=[${r.err.trim()}]")
        }
        sb.append("CASES ${if (passed == CASES.size) "PASS" else "FAIL"} ($passed/${CASES.size})")
        return sb.toString()
    }

    /**
     * Bug 3 / 宿主 ClassLoader 通道。
     *
     * A：不装 host loader，直接 `getInterface(Class)` —— 走 `scriptProxyForClass`，
     *    只靠 Class 自带的 loader。这是 Bug 3 的最小复现。
     * B：装 host loader 后 `Class.forName` 能解析插件 dex 里的类。
     * C：装 host loader 后匿名继承插件 dex 里的抽象类（P1 的真正目标）。
     */
    private fun runBridgeCases(context: Context): String {
        val dex = File(context.getExternalFilesDir(null) ?: context.filesDir, "bridge.dex")
        if (!dex.exists()) {
            return "BRIDGE SKIP (missing ${dex.absolutePath})"
        }
        val sb = StringBuilder()
        var passed = 0
        var total = 0
        val optDir = File(context.cacheDir, "probe_odex").apply { mkdirs() }
        val loader = try {
            DexClassLoader(dex.absolutePath, optDir.absolutePath, null, context.classLoader)
        } catch (t: Throwable) {
            return "BRIDGE FAIL (DexClassLoader: ${t.javaClass.name}: ${t.message})"
        }
        val bridgeClass = try {
            loader.loadClass("qedge.bridge.Bridge")
        } catch (t: Throwable) {
            return "BRIDGE FAIL (loadClass: ${t.javaClass.name}: ${t.message})"
        }

        // A：不装 host loader，只传 Class 对象
        total++
        run {
            val r = evalCase(
                """
                void run() { print("proxy-ok"); }
                Object p = this.getInterface(bridgeClass);
                p.run();
                """.trimIndent(),
                before = { engine -> engine.setGlobal("bridgeClass", bridgeClass) }
            )
            val ok = r.code == 0 && r.out.contains("proxy-ok") && r.err.isEmpty()
            if (ok) passed++
            sb.appendLine("bridge-A-getinterface code=${r.code} ok=$ok out=[${r.out.trim()}] err=[${r.err.trim()}]")
        }

        // B：装 host loader 后按类名解析
        total++
        run {
            val r = evalCase(
                """
                Class c = Class.forName("qedge.bridge.Bridge");
                print("found:" + c.getName());
                """.trimIndent(),
                before = { engine -> JavaBridge.installHostClassLoader(loader) }
            )
            val ok = r.code == 0 && r.out.contains("found:qedge.bridge.Bridge") && r.err.isEmpty()
            if (ok) passed++
            sb.appendLine("bridge-B-forName code=${r.code} ok=$ok out=[${r.out.trim()}] err=[${r.err.trim()}]")
        }

        // C：匿名继承插件 dex 里的抽象类
        total++
        run {
            val r = evalCase(
                """
                Base b = new qedge.bridge.Base() {
                    void tick() { print("tick"); }
                };
                b.tick();
                print("/" + b.name());
                """.trimIndent(),
                before = { engine -> JavaBridge.installHostClassLoader(loader) }
            )
            val ok = r.code == 0 && r.out.contains("tick") && r.out.contains("/base") && r.err.isEmpty()
            if (ok) passed++
            sb.appendLine("bridge-C-subclass code=${r.code} ok=$ok out=[${r.out.trim()}] err=[${r.err.trim()}]")
        }

        // D：命名脚本类 extends 插件 dex 里的抽象类（与匿名写法共用子类桥）
        total++
        run {
            val r = evalCase(
                """
                class MyCb extends qedge.bridge.Base {
                    void tick() { print("ntick"); }
                }
                MyCb cb = new MyCb();
                cb.tick();
                print("/" + cb.name());
                """.trimIndent(),
                before = { engine -> JavaBridge.installHostClassLoader(loader) }
            )
            val ok = r.code == 0 && r.out.contains("ntick") && r.out.contains("/base") && r.err.isEmpty()
            if (ok) passed++
            sb.appendLine("bridge-D-named-class code=${r.code} ok=$ok out=[${r.out.trim()}] err=[${r.err.trim()}]")
        }

        sb.append("BRIDGE ${if (passed == total) "PASS" else "FAIL"} ($passed/$total)")
        return sb.toString()
    }

    /** B-5 用：Java 侧重载，用来观察基本类型实参选中了哪个重载。 */
    class OverloadProbe {
        fun pick(x: Int): String = "int"
        fun pick(x: Long): String = "long"
        fun narrow(x: Int): String = "narrow-int"
    }

    /** 把脚本里的对象/代理带回 Kotlin 侧。 */
    class ValueHolder {
        @JvmField
        var value: Any? = null
    }

    /** 脚本里的 `uiHelper.post(runnable)`：模拟宿主把回调投到 UI 线程。 */
    object UiHelper {
        fun post(action: Runnable) {
            JavaBridge.ui(action)
        }
    }

    /**
     * C-4：主线程调用代理的非 void 方法，而脚本线程正持闸门。
     *
     * 旧实现直接 `NativeBsh.lambdaCall` 死等闸门（直到后台脚本跑完），新实现
     * 只等 200ms 就返回返回类型的默认值。这里用「后台忙等 1.5s 持闸门」构造场景：
     * 主线程 `compare` 的耗时必须远小于忙等剩余时间。
     */
    private fun runCallbackCase(): String {
        val err = StringBuilder()
        val host = object : BshHost {
            override fun onOutput(text: String) {}
            override fun onError(text: String) {
                err.append(text)
            }
            override fun onResult(text: String) {}
        }
        val engine = BshEngine.create(host) ?: return "CALLBACK FAIL (engine unavailable)"
        try {
            val holder = ValueHolder()
            engine.setGlobal("holder", holder)
            val setup = engine.eval(
                """
                java.util.Comparator c = (a, b) -> { return a; };
                holder.value = c;
                """.trimIndent()
            )
            val comp = holder.value as? Comparator<*>
                ?: return "CALLBACK FAIL (setup=$setup err=[${err.toString().trim()}])"
            // 忙等期间不放闸门（与 Thread.sleep 不同），模拟脚本线程长时间跑任务。
            val busy = Thread {
                engine.eval(
                    "long end = System.currentTimeMillis() + 1500; " +
                        "while (System.currentTimeMillis() < end) { }"
                )
            }.apply { isDaemon = true; start() }
            Thread.sleep(200)
            var elapsed = -1L
            var result: Any? = null
            var thrown: Throwable? = null
            val latch = java.util.concurrent.CountDownLatch(1)
            android.os.Handler(android.os.Looper.getMainLooper()).post {
                try {
                    val t0 = System.nanoTime()
                    @Suppress("UNCHECKED_CAST")
                    result = (comp as Comparator<Any?>).compare(1, 2)
                    elapsed = (System.nanoTime() - t0) / 1_000_000
                } catch (t: Throwable) {
                    thrown = t
                }
                latch.countDown()
            }
            val done = latch.await(5, java.util.concurrent.TimeUnit.SECONDS)
            busy.join(4000)
            val ok = done && thrown == null && elapsed in 0..800
            return "fix-c4-main-nonvoid ok=$ok elapsed=${elapsed}ms result=$result " +
                "thrown=$thrown\nCALLBACK ${if (ok) "PASS" else "FAIL"} (${if (ok) 1 else 0}/1)"
        } finally {
            engine.close()
        }
    }

    /**
     * L-1：脚本线程在 `Thread.sleep` 期间让出了闸门，另一线程直接经 [NativeBsh.destroy]
     * 销毁会话。sleep 返回后脚本不能踩到已释放的会话，应以 "session closed" 停止；
     * 随后新建会话（很可能复用同一句柄地址）必须仍可正常执行。
     */
    private fun runDestroyWhileBlockedCase(): String {
        val out = StringBuilder()
        val err = StringBuilder()
        val host = object : BshHost {
            override fun onOutput(text: String) { out.append(text) }
            override fun onError(text: String) { err.append(text) }
            override fun onResult(text: String) { out.append(text) }
        }
        val handle = me.lengyu.rbsh.engine.NativeBsh.create(host)
        if (handle == 0L) return "DESTROY FAIL (engine unavailable)"
        var code = -1
        val evalThread = Thread {
            code = me.lengyu.rbsh.engine.NativeBsh.eval(
                handle,
                "Thread.sleep(2500); String v = String.valueOf(7); print(\"AFTER_SLEEP\");"
            )
        }.apply { isDaemon = true; start() }
        Thread.sleep(800)
        me.lengyu.rbsh.engine.NativeBsh.destroy(handle)
        val destroyed = !me.lengyu.rbsh.engine.NativeBsh.hasFunction(handle, "nope")
        evalThread.join(8000)
        val finished = !evalThread.isAlive
        val stopped = code != 0 && err.toString().contains("session closed") &&
            !out.toString().contains("AFTER_SLEEP")
        // 旧会话已销毁：带旧句柄的回调必须被拒绝，不能进入原生侧。
        val stale = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "print(1+1)")
        // 新会话紧跟在销毁之后创建，地址极可能被复用，验证不会被旧状态影响。
        val h2 = me.lengyu.rbsh.engine.NativeBsh.create(host)
        val fresh = me.lengyu.rbsh.engine.NativeBsh.eval(h2, "print(20 + 22);")
        me.lengyu.rbsh.engine.NativeBsh.destroy(h2)
        val ok = destroyed && finished && stopped && stale != 0 && fresh == 0 &&
            out.toString().contains("42")
        return "fix-l1-destroy-while-blocked ok=$ok destroyed=$destroyed finished=$finished " +
            "code=$code stale=$stale fresh=$fresh out=[${out.toString().trim()}] " +
            "err=[${err.toString().trim()}]\nDESTROY ${if (ok) "PASS" else "FAIL"} (${if (ok) 1 else 0}/1)"
    }

    /**
     * I-11：线程 A 在 `synchronized` 块内阻塞调用（让出闸门），线程 B 随后进入会话去拿
     * 同一把监视器。B 握着闸门等监视器就会与 A 互等：A 睡醒后永远等不到闸门。
     * 正常结果：A 先结束，B 随后拿到锁，两个线程都返回。
     */
    private fun runSyncDeadlockCase(): String {
        val out = StringBuilder()
        val host = object : BshHost {
            override fun onOutput(text: String) { out.append(text) }
            override fun onError(text: String) { out.append(text) }
            override fun onResult(text: String) {}
        }
        val handle = me.lengyu.rbsh.engine.NativeBsh.create(host)
        if (handle == 0L) return "SYNC FAIL (engine unavailable)"
        me.lengyu.rbsh.engine.NativeBsh.setGlobal(handle, "lock", Any())
        var codeA = -1
        var codeB = -1
        val a = Thread {
            codeA = me.lengyu.rbsh.engine.NativeBsh.eval(
                handle,
                "synchronized (lock) { Thread.sleep(1500); } print(\"A-done\");"
            )
        }.apply { isDaemon = true; start() }
        Thread.sleep(600)
        val b = Thread {
            codeB = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "synchronized (lock) { print(\"B-got\"); }")
        }.apply { isDaemon = true; start() }
        b.join(12000)
        a.join(4000)
        val text = out.toString()
        val ok = !a.isAlive && !b.isAlive && codeA == 0 && codeB == 0 &&
            text.indexOf("A-done") >= 0 && text.indexOf("A-done") < text.indexOf("B-got")
        me.lengyu.rbsh.engine.NativeBsh.destroy(handle)
        return "fix-i11-sync-deadlock ok=$ok codeA=$codeA codeB=$codeB out=[${text.trim()}]\n" +
            "SYNC ${if (ok) "PASS" else "FAIL"} (${if (ok) 1 else 0}/1)"
    }

    /**
     * L-3：线程 A 的脚本在 `Thread.sleep` 处挂起期间，线程 B 在同一会话里跑另一个 `package` 的脚本；
     * A 恢复后仍要按自己的 package 解析类名（修复前 B 结束时会把 package 复位成 null）。
     */
    private fun runFixL3Case(): String {
        val out = StringBuilder()
        val host = object : BshHost {
            override fun onOutput(text: String) { out.append(text) }
            override fun onError(text: String) { out.append(text) }
            override fun onResult(text: String) {}
        }
        val handle = me.lengyu.rbsh.engine.NativeBsh.create(host)
        if (handle == 0L) return "SYNC FAIL (engine unavailable)"
        var codeA = -1
        var codeB = -1
        val a = Thread {
            codeA = me.lengyu.rbsh.engine.NativeBsh.eval(
                handle,
                "package java.util; Thread.sleep(1500); print(\"A-resolved \" + Objects.isNull(null));"
            )
        }.apply { isDaemon = true; start() }
        Thread.sleep(600)
        val b = Thread {
            codeB = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "package foo.bar; print(\"B-ran\");")
        }.apply { isDaemon = true; start() }
        b.join(12000)
        a.join(12000)
        val text = out.toString()
        val ok = !a.isAlive && !b.isAlive && codeA == 0 && codeB == 0 &&
            text.contains("A-resolved true") && text.contains("B-ran")
        me.lengyu.rbsh.engine.NativeBsh.destroy(handle)
        return "fix-l3-suspend-file-state ok=$ok codeA=$codeA codeB=$codeB out=[${text.trim()}]\n" +
            "L3 ${if (ok) "PASS" else "FAIL"} (${if (ok) 1 else 0}/1)"
    }

    /** J-1（对象数组回写分帧）与 P-6（解析深度上限）。 */
    private fun runFixRound2Cases(filesDir: File): String {
        val out = StringBuilder()
        val err = StringBuilder()
        val h = object : BshHost {
            override fun onOutput(text: String) { out.append(text) }
            override fun onError(text: String) { err.append(text) }
            override fun onResult(text: String) {}
        }
        val handle = me.lengyu.rbsh.engine.NativeBsh.create(h)
        val results = mutableListOf<String>()
        // I-10 用的脚本文件：一个只声明变量，一个递归 source 自身
        val selfPath = File(filesDir, "i10_self.java").absolutePath
        File(filesDir, "i10_leaf.java").writeText("int leafV = 41;\n")
        File(filesDir, "i10_self.java").writeText("this.interpreter.source(\"$selfPath\");\n")
        for (c in listOf(
            // I-10：source() 递归受深度上限保护；普通 source 仍正常
            arrayOf<Any>("i10-source-leaf", "this.interpreter.source(\"${File(filesDir, "i10_leaf.java").absolutePath}\"); print(leafV + 1);", 0, "42"),
            arrayOf<Any>("i10-source-self", "this.interpreter.source(\"$selfPath\"); print(\"AFTER\");", 2, "StackOverflowError"),
            arrayOf<Any>("j1-big-object-array", "String[] a = new String[600]; java.util.Arrays.asList(a); print(\"J1_OK\");", 0, "J1_OK"),
            arrayOf<Any>("j1-writeback", "String[] a = new String[600]; java.util.Arrays.fill(a, \"q\"); print(a[599]);", 0, "q"),
            arrayOf<Any>("p6-deep-100", "print(" + "(".repeat(100) + "1" + ")".repeat(100) + ");", 0, "1"),
            arrayOf<Any>("p6-deep-20000", "print(" + "(".repeat(20000) + "1" + ")".repeat(20000) + ");", 2, ""),
            arrayOf<Any>("p6-deep-300", "print(" + "(".repeat(300) + "1" + ")".repeat(300) + ");", 2, ""),
            // I-4：内层 catch 不命中，外层必须拿到原始异常对象（自定义异常没有 (String) 构造器）
            arrayOf<Any>(
                "i4-java-exception",
                "String r = \"none\"; try { try { new java.io.FileInputStream(\"/no/such/f\"); } catch (NumberFormatException e) {} } " +
                    "catch (java.io.IOException e) { r = \"outer:\" + (e instanceof java.io.IOException) + \":\" + e.getMessage().contains(\"no/such\"); } print(r);",
                0, "outer:true:true"
            ),
            // I-5：脚本内 this.eval 不能清掉外层状态
            arrayOf<Any>("i5-nested-eval-expr", "int r = this.eval(\"40 + 2;\"); print(r);", 0, "42"),
            // I-6：被调函数 / 静态方法不能读写调用方的局部变量
            arrayOf<Any>("i6-func-read", "int f() { return secret; } int m() { int secret = 42; return f(); } int g = -1; try { g = m(); } catch (Exception e) {} print(g);", 0, "-1"),
            arrayOf<Any>("i6-func-write", "int f() { n = 9; return n; } int m() { int n = 1; f(); return n; } print(m());", 0, "1"),
            arrayOf<Any>("i6-func-global", "int g = 5; int f() { g = g + 1; return g; } print(f()); print(g);", 0, "6\n6"),
            arrayOf<Any>("i6-static-read", "class C { static int s() { return secret; } } int m() { int secret = 42; return C.s(); } int g = -1; try { g = m(); } catch (Exception e) {} print(g);", 0, "-1"),
            // P-13：可变参数必须在末位；浮点字面量溢出报错
            arrayOf<Any>("p13-varargs-pos", "int f(int... a, int b) { return 1; }", 2, "varargs parameter must be the last"),
            arrayOf<Any>("p13-varargs-ok", "int f(int a, int... b) { return a + b.length; } print(f(1, 2, 3));", 0, "3"),
            arrayOf<Any>("p13-float-overflow", "double d = 1e400;", 2, "floating-point number too large"),
            arrayOf<Any>("p13-float-ok", "double d = 1e300; float f = 1e30f; print(d > 0); print(f > 0);", 0, "true\ntrue"),
            // I-2：++/--/+= 对下标和成员目标只求值一次
            arrayOf<Any>("i2-index", "int[] a = {0,0,0}; int i = 0; a[i++]++; print(a[0] + \",\" + a[1] + \",\" + i);", 0, "1,0,1"),
            arrayOf<Any>("i2-index-dec", "int[] a = {5,0}; int i = 0; int r = a[i++]--; print(r + \",\" + a[0] + \",\" + a[1] + \",\" + i);", 0, "5,4,0,1"),
            arrayOf<Any>("i2-member", "class C { int count; C() { count = 0; } } C c = new C(); int n = 0; C get() { n++; return c; } get().count += 1; print(c.count + \",\" + n);", 0, "1,1"),
            arrayOf<Any>("i2-member-inc", "class C { int count; C() { count = 0; } } C c = new C(); c.count++; ++c.count; print(c.count);", 0, "2"),
            arrayOf<Any>("i2-static", "class D { static int s = 1; } D.s += 2; D.s++; print(D.s);", 0, "4"),
            // P-1 / P-2 / P-3：C 风格数组声明、lambda 数组形参、字符串代理对
            arrayOf<Any>("p1-decl", "int a[]; a = new int[2]; a[1] = 3; int b[] = new int[]{1, 2}; print(a[1] + \",\" + b[0]);", 0, "3,1"),
            arrayOf<Any>("p1-field", "class F { int a[]; int x, y[]; } F f = new F(); f.a = new int[]{4}; f.y = new int[]{5}; print(f.a[0] + \",\" + f.y[0]);", 0, "4,5"),
            arrayOf<Any>("p1-param-foreach", "int sum(int a[]) { int s = 0; for (int x[] : new int[][]{{1,2},{3}}) { for (int v : x) { s += v; } } return s + a[0]; } print(sum(new int[]{10}));", 0, "16"),
            arrayOf<Any>("p1-bad-size", "int a[2];", 2, "expected Semi"),
            arrayOf<Any>("p2-lambda-array-param", "java.util.function.Function<String[], Integer> f = (String[] a) -> a.length; String[] xs = new String[]{\"a\",\"b\"}; print(f.apply(xs));", 0, "2"),
            arrayOf<Any>("p3-surrogate-string", "String s = \"\\uD83D\\uDE00\"; print(s + \"|\" + \"\\uD83D\".length());", 0, "\uD83D\uDE00|1"),
            arrayOf<Any>("p3-surrogate-textblock", "print(\"\"\"x\\uD83D\\uDE00\"\"\");", 0, "x\uD83D\uDE00"),
            arrayOf<Any>("p3-bad-escape", "String s = \"\\uZZZZ\";", 2, "Illegal unicode escape"),
            // P-4 / P-5：八进制转义、Long.MIN_VALUE 字面量
            arrayOf<Any>("p4-string-octal", "print(\"\\101\\0\\7\" + \"|\" + \"\\101\".length());", 0, "A\u0000\u0007|1"),
            arrayOf<Any>("p4-string-boundary", "print(\"\\400\\377\".length());", 0, "3"),
            arrayOf<Any>("p4-char-octal", "char c = '\\101'; print(c);", 0, "A"),
            arrayOf<Any>("p4-textblock-octal", "print(\"\"\"\\101\"\"\");", 0, "A"),
            arrayOf<Any>("p4-bad-escape", "print(\"\\q\");", 2, "Illegal escape character"),
            arrayOf<Any>("p5-long-min", "long x = -9223372036854775808L; long y = 9223372036854775807L; print(x == Long.MIN_VALUE); print(y + \"|\" + (x - 1 == y));", 0, "true\n9223372036854775807|true"),
            arrayOf<Any>("p5-long-hex-min", "long x = 0x8000000000000000L; print(x == Long.MIN_VALUE);", 0, "true"),
            arrayOf<Any>("p5-long-too-large", "long x = 9223372036854775808L;", 2, "too large"),
            // T-2：`while (true) { x = 1; break; }` 之后读取 x 不应误报未初始化
            arrayOf<Any>("t2-while-true", "int x; while (true) { x = 1; break; } print(x);", 0, "1"),
            arrayOf<Any>("t2-for-forever", "int x; for (;;) { x = 2; break; } print(x);", 0, "2"),
            arrayOf<Any>("t2-while-cond-still-checked", "int x; while (false) { x = 1; } print(x);", 2, "initialized"),
            // I-3：字符串长度 / 下标 / charAt 按 UTF-16 码元
            arrayOf<Any>("i3-length-charat", "String s = \"\\uD83D\\uDE00x\"; print(s.length() + \"|\" + s.charAt(0) + \"|\" + s.charAt(1) + \"|\" + s.charAt(2));", 0, "3|\\uD83D|\\uDE00|x"),
            arrayOf<Any>("i3-index-substring", "String s = \"a\\uD83D\\uDE00b\"; print(s[1] + \"|\" + s.substring(0, 1) + \"|\" + s.substring(0, 3) + \"|\" + s.indexOf(\"b\") + \"|\" + s.lastIndexOf(\"a\"));", 0, "\\uD83D|a|a\uD83D\uDE00|3|0"),
            arrayOf<Any>("i3-tochararray", "String s = \"\\uD83D\\uDE00\"; char[] c = s.toCharArray(); print(c.length + \"|\" + (c[0] == s.charAt(0)));", 0, "2|true"),
            arrayOf<Any>("i3-oob", "String s = \"\\uD83D\\uDE00\"; print(s.charAt(2));", 2, "StringIndexOutOfBounds"),
            // J-2 / J-3：多维数组回传 Java、被吞掉的 Java 异常不应污染 throw
            arrayOf<Any>("j2-multidim-roundtrip", "Object o = java.lang.reflect.Array.newInstance(int[].class, 2); int[][] m = (int[][]) o; m[0] = new int[]{7, 8}; m[1] = new int[3]; print(m.getClass().getName() + \"|\" + java.util.Arrays.deepToString(m) + \"|\" + m[1][2]);", 0, "[[I|[[7, 8], [0, 0, 0]]|0"),
            arrayOf<Any>("j3-throw-string", "try { Object c = NoSuchClassxyz.class; throw \"boom\"; } catch (e) { print(e); }", 0, "boom"),
            // T-1：类型检查错误带所在位置
            arrayOf<Any>("t1-top-level-location", "int a = 1; int x; while (false) { x = 1; } print(x);", 2, "initialized (in top-level statement 4 (at line 1))"),
            arrayOf<Any>("t1-method-location", "class C { int m() { int x; while (false) { x = 1; } return x; } }", 2, "initialized (in statement at line 1) (in method C.m) (in class C)"),
            arrayOf<Any>("t1-function-location", "int f() { int x; while (false) { x = 1; } return x; }", 2, "initialized (in statement at line 1) (in function f)"),
            arrayOf<Any>("fix-t3-shadow-tvar", "class Box3<T> { <T> T id(T x) { return x; } T wrap(T x) { return x; } } Box3<String> b = new Box3<String>(); print(b.id(1) + \" \" + b.wrap(\"w\"));", 0, "1 w"),
            arrayOf<Any>("fix-t3-shadow-tvar-nested", "class Box4<T> { <T> T pick(T a, T b) { return a; } } Box4<Integer> b = new Box4<Integer>(); print(b.pick(\"s\", \"t\") + \" \" + b.<String>pick(\"u\", \"v\"));", 0, "s u"),
            arrayOf<Any>("fix-p7-int-width", "print(037777777777 + \" \" + 0xFFFFFFFF + \" \" + 0xFFFFFFFFL + \" \" + 020000000000 + \" \" + 0x7FFFFFFF + \" \" + 0777777777777L);", 0, "-1 -1 4294967295 -2147483648 2147483647 68719476735"),
            arrayOf<Any>("fix-p7-octal-overflow", "int x = 0777777777777;", 2, "integer number too large"),
            arrayOf<Any>("fix-p7-hex-overflow", "int x = 0x1FFFFFFFF;", 2, "integer number too large"),
            arrayOf<Any>("fix-p7-bin-overflow", "int x = 0b100000000000000000000000000000000;", 2, "integer number too large"),
            arrayOf<Any>("fix-p8-unclosed-string", "int a = 1;\nString s = \"abc\nprint(s);", 2, "line 2: unclosed string literal"),
            arrayOf<Any>("fix-p8-multiline-allowed", "String t = \"x\\ny\";\nprint(t.length() + \"|\" + \"\\n\".length() + \"|\" + \"ab\".length() + \"|\" + t);", 0, "3|1|2|x\ny"),
            arrayOf<Any>("fix-p10-compare-stmt", "int a = 1; int b = 2; int c = 3; int d = 4;\nboolean r = a < b && c > d;\nprint(r);", 0, "false"),
            arrayOf<Any>("fix-p10-compare-expr-stmt", "int a = 1; int b = 2; int c = 3; int d = 4;\na < b && c > d;\nprint(\"done\");", 0, "done"),
            arrayOf<Any>("fix-p10-compare-parens", "int a = 1; int b = 2; int c = 3; int d = 4;\nif (a < b && c > d) print(\"yes\");\nprint(a < b && c > d ? 1 : 2);", 0, "2"),
            arrayOf<Any>("fix-p10-generic-still-works", "java.util.List<String> l = new java.util.ArrayList<String>(); l.add(\"x\"); print(l.size() + \" \" + l.get(0));", 0, "1 x"),
            arrayOf<Any>("fix-p11-lowercase-cast", "class foo { int v = 7; }\nObject o = new foo();\nprint(((foo) o).v);", 0, "7"),
            arrayOf<Any>("fix-p11-upper-var-minus", "int Flag = 5;\nprint((Flag) - 1);", 0, "4"),
            arrayOf<Any>("fix-p11-upper-var-plus", "int X = 5;\nprint((X) + 2);", 0, "7"),
            arrayOf<Any>("fix-p11-cast-minus-kept", "long L = 9;\nprint((int) - L + \" \" + (double) + 2);", 0, "-9 2.0"),
            arrayOf<Any>("fix-p11-upper-class-cast", "Object o = \"ab\";\nprint(((String) o).length());", 0, "2"),
            arrayOf<Any>("fix-t4-known-class-cache", "import java.util.*;\nList<String> t4a = new ArrayList<String>();\nt4a.add(\"p\");\nList<String> t4b = new ArrayList<String>(t4a);\nt4b.add(\"q\");\nprint(t4b.size() + \" \" + NoSuchT4.z);", 2, "NoSuchT4"),
            arrayOf<Any>("fix-t4-known-class-cache-ok", "import java.util.*;\nList<String> t4c = new ArrayList<String>();\nMap<String, Integer> t4d = new HashMap<String, Integer>();\nt4c.add(\"a\"); t4c.add(\"b\"); t4d.put(\"k\", 3);\nprint(t4c.size() + \" \" + t4c.get(1) + \" \" + t4d.get(\"k\") + \" \" + ArrayList.class.getSimpleName());", 0, "2 b 3 ArrayList"),
            arrayOf<Any>("fix-p9-tc-line", "int p9a = 1;\nint p9b;\nprint(p9b);", 2, "top-level statement 3 (at line 3)"),
            arrayOf<Any>("fix-p9-runtime-line", "int p9c = 1;\nObject p9d = null;\nprint(p9d.toString());", 2, "at line 3"),
            arrayOf<Any>("fix-p9-last-line-ok", "int p9e = 1;\nprint(p9e);", 0, "1"),
            arrayOf<Any>("fix-i13-unknown-class", "int i13a = 0;\nfor (int i13i = 0; i13i < 3; i13i++) { i13a += i13i; }\nprint(i13a + \" \" + NoSuchI13.q);", 2, "NoSuchI13"),
            arrayOf<Any>("fix-p9-tc-body-line", "int p9l() {\n  int a = 1;\n  int p9r;\n  return a + p9r;\n}\nint p9m = p9l();", 2, "initialized (in statement at line 4)"),
            arrayOf<Any>("fix-p9-tc-nested-line", "class P9N {\n  int f() {\n    if (true) {\n      int a = 1;\n      int p9s;\n      return a + p9s;\n    }\n    return 0;\n  }\n}\nnew P9N();", 2, "initialized (in statement at line 6)"),
            arrayOf<Any>("fix-p9-rt-nested-line", "int p9n() {\n  if (true) {\n    Object b = null;\n    return b.hashCode();\n  }\n  return 0;\n}\nint p9o = p9n();", 2, "at line 4"),
            arrayOf<Any>("fix-p9-lambda-line", "java.util.function.Supplier<Integer> p9p = () -> {\n  int a = 1;\n  Object b = null;\n  return b.hashCode();\n};\nint p9q = p9p.get();", 2, "at line 4)"),
            arrayOf<Any>("fix-p9-static-init-line", "class P9S {\n  static int v = 1;\n  static {\n    int a = v;\n    Object b = null;\n    v = b.hashCode();\n  }\n}\nnew P9S();", 2, "at line 6)"),
            arrayOf<Any>("fix-p9-instance-init-line", "class P9T {\n  {\n    int a = 1;\n    Object b = null;\n    int c = b.hashCode();\n  }\n}\nnew P9T();", 2, "at line 5)"),
            arrayOf<Any>("fix-p9-body-line", "int p9h() {\n  int a = 1;\n  Object b = null;\n  return a + ((String) b).length();\n}\nint p9i = p9h();", 2, "at line 4"),
            arrayOf<Any>("fix-p9-method-line", "class P9M {\n  int f(int n) {\n    if (n > 1) {\n      Object b = null;\n      return b.hashCode();\n    }\n    return n;\n  }\n}\nP9M m = new P9M();\nint p9j = m.f(3);", 2, "at line 5"),
            arrayOf<Any>("fix-p9-body-ok", "int p9k(int n) {\n  int s = 0;\n  for (int i = 0; i < n; i++) { s += i; }\n  return s;\n}\nprint(p9k(5));", 0, "10"),
            arrayOf<Any>("fix-p9-parse-col", "int p9f = 1;\nint p9g = (2 + ;", 2, "Parse error at line 2 col 16"),
            arrayOf<Any>("fix-i13-foreach-lazy", "java.util.List<Integer> fe = new java.util.ArrayList<Integer>();\nfor (int fei = 0; fei < 5; fei++) { fe.add(fei); }\nint fes = 0; int fen = 0;\nfor (Integer x : fe) { fes += x; fen++; if (x == 3) { break; } }\njava.util.Iterator<Integer> fit = java.util.stream.Stream.iterate(1, y -> y + 1).iterator();\nint feb = 1;\nfor (Integer z : (Iterable<Integer>) () -> fit) { feb = feb * z; if (z >= 5) { break; } }\nprint(fes + \" \" + fen + \" \" + feb + \" \" + fe.size());", 0, "6 4 120 5"),
            arrayOf<Any>("fix-i13-foreach-continue", "java.util.Set<String> fset = new java.util.LinkedHashSet<String>();\nfset.add(\"a\"); fset.add(\"b\"); fset.add(\"c\");\nStringBuilder fsb = new StringBuilder();\nfor (String s : fset) { if (s.equals(\"b\")) { continue; } fsb.append(s); }\nprint(fsb.toString());", 0, "ac"),
            arrayOf<Any>("fix-i13-foreach-not-iterable", "Object fno = new Object();\nfor (Object o : fno) { print(o); }", 2, "not iterable"),
            arrayOf<Any>("fix-i13-script-class", "class I13Box { int v; I13Box(int v) { this.v = v; } int get() { return v; } }\nI13Box b = new I13Box(4);\nint i13s = 0;\nfor (int i13i = 0; i13i < 50; i13i++) { i13s += b.get(); }\nprint(i13s + \" \" + I13Box.class.getSimpleName());", 0, "200 I13Box"),
            arrayOf<Any>("fix-p14-lambda-nested", "java.util.function.Function<Integer, Integer> f = (x) -> (x + 1) * (x + 2);\nint p14c = 0;\nfor (int p14i = 0; p14i < 3; p14i++) { p14c = f.apply(p14c); }\nprint(p14c + \" \" + ((java.util.function.Supplier<Integer>) () -> (1 + 2) * (3 + 4)).get());", 0, "182 21"),
            arrayOf<Any>("fix-p14-unbalanced", "int p14d = (1 + 2;\nprint(p14d);", 2, "Parse error"),
            arrayOf<Any>("fix-p14-ops", "int p14a = 8; p14a >>>= 1; p14a <<= 2; p14a >>= 1; int p14b = p14a >= 8 && p14a <= 20 ? p14a++ : 0; print(p14a + \" \" + p14b + \" \" + (1_0.5 + 0x1_0 + 0b1_01));", 0, "9 8 31.5"),
            arrayOf<Any>("fix-j4-self-array","Object[] a = new Object[1]; a[0] = a; java.util.Objects.requireNonNull(a); print(\"survived\");", 2, "array nesting too deep or self-referencing array"),
            arrayOf<Any>("fix-j4-deep-array", "int[][] g = new int[2][2]; g[1][1] = 9; print(java.util.Arrays.deepToString(g) + \" \" + g[1][1]);", 0, "[[0, 0], [0, 9]] 9"),
            // I-12：与 Java 不一致的零散语义
            arrayOf<Any>("fix-i12-int-cast", "int a = (int) 1e20; int b = (int) -1e20; int c = (byte) 1e20; print(a + \" \" + b + \" \" + c + \" \" + ((int) 1.9));", 0, "2147483647 -2147483648 -1 1"),
            arrayOf<Any>("fix-i12-bool-bit", "int i = 0; boolean r = false & (++i > 0); print(r + \" \" + i + \" \" + (true | false) + \" \" + (true ^ true) + \" \" + (false ^ true));", 0, "false 1 true false true"),
            arrayOf<Any>("fix-i12-eq-ignore-case", "print(\"ÄÖÜ\".equalsIgnoreCase(\"äöü\") + \" \" + \"STRASSE\".equalsIgnoreCase(\"straße\") + \" \" + \"Σ\".equalsIgnoreCase(\"ς\"));", 0, "true false true"),
            arrayOf<Any>("fix-i12-compare-to", "print(\"apple\".compareTo(\"banana\") + \" \" + \"b\".compareTo(\"a\") + \" \" + \"ab\".compareTo(\"abc\") + \" \" + \"abc\".compareTo(\"ab\") + \" \" + \"apple\".compareTo(\"apple\"));", 0, "-1 1 -1 1 0"),
            arrayOf<Any>("fix-i12-trim", "String s = \"\\t x \\u3000\"; print(s.trim().length() + \" \" + \"\\u3000y\".strip().length() + \" \" + \"\\u00A0z\".trim().length());", 0, "3 1 2"),
            arrayOf<Any>("fix-i12-static-on-instance", "class U12 { static int f(int x) { return x * 2; } int g() { return 3; } } U12 u = new U12(); print(u.f(21) + \" \" + U12.f(5) + \" \" + u.g());", 0, "42 10 3"),
            arrayOf<Any>("fix-i12-compare-to-missing", "class P12 { int v; } P12 p = new P12(); p.v = 1; P12 q = new P12(); q.v = 2; print(p.compareTo(q));", 2, "cannot resolve method: compareTo"),
            arrayOf<Any>("fix-i12-compare-to-user", "class C12 { int v; int compareTo(Object o) { return v - ((C12) o).v; } } C12 p = new C12(); p.v = 1; C12 q = new C12(); q.v = 2; print(p.compareTo(q) + \" \" + q.compareTo(p));", 0, "-1 1"),
            // I-9：未初始化的基本类型局部变量取默认值（直接读取由类型检查拦截）
            arrayOf<Any>("i9-typecheck-rejects", "int x; print(x + 1);", 2, "might not have been initialized"),
            arrayOf<Any>("i9-default-primitive", "int x; while (true) { if (true) { break; } x = 5; } long l; while (true) { if (true) { break; } l = 7; } print(x + \",\" + l);", 0, "0,0"),
            arrayOf<Any>("i9-default-object", "String s; while (true) { if (true) { break; } s = \"a\"; } print(s + \"|null\");", 0, "null|null"),
            // I-8：复合赋值与三目按声明类型收口（Java 的隐式窄化）
            arrayOf<Any>("i8-compound-int", "int x = 1; x += 0.5; String w(int a) { return \"int\"; } String w(double a) { return \"double\"; } print(x + \",\" + w(x));", 0, "1,int"),
            arrayOf<Any>("i8-compound-long", "long x = 1; x += 1e20; print(x);", 0, "9223372036854775807"),
            arrayOf<Any>("i8-compound-short", "short s = 100; s += 40000.9; byte b = 1; b *= 300; char c = 'a'; c += 2; print(s + \"|\" + b + \"|\" + c);", 0, "-25436|44|c"),
            arrayOf<Any>("i8-compound-double", "double d = 1; d += 0.5; print(d);", 0, "1.5"),
            arrayOf<Any>("i8-ternary-int", "boolean f = false; int x = f ? 1 : 2.0; String w(int a) { return \"int\"; } String w(double a) { return \"double\"; } print(x + \",\" + w(x));", 0, "2,int"),
            // I-1：闭包按引用共享作用域，对外部变量的修改对外可见
            arrayOf<Any>("i1-counter", "int n = 1; inc = () -> n = n + 1; inc(); inc(); print(n);", 0, "3"),
            arrayOf<Any>("i1-read-after-modify", "int x = 1; java.util.function.IntSupplier f = () -> x; x = 2; print(f.getAsInt());", 0, "2"),
            arrayOf<Any>("i1-as-arg", "int total = 0; int applyTwice(java.util.function.IntUnaryOperator o) { o.applyAsInt(1); return o.applyAsInt(2); } java.util.function.IntUnaryOperator op = v -> { total = total + v; return v * 2; }; int r = applyTwice(op); print(r + \",\" + total);", 0, "4,3"),
            arrayOf<Any>("i1-loop-capture", "int a = -1; for (int i = 0; i < 3; i++) { java.util.function.IntSupplier f = () -> i; a = f.getAsInt(); } print(a);", 0, "2"),
            arrayOf<Any>("i1-typed-assign", "int n = 1; java.lang.Runnable r = () -> n = n + 1; r.run(); r.run(); print(n);", 0, "3"),
            // I-7：未传出的 lambda 不登记；传给 Java 的（含只带 id 标记的路径）回调仍可用
            arrayOf<Any>("i7-lambda-direct", "java.util.function.Supplier s = () -> 7; print(s.get());", 0, "7"),
            arrayOf<Any>("i7-lambda-via-object", "Object[] a = new Object[] {(java.util.function.Supplier) () -> 7}; Object o = a[0]; java.util.function.Supplier s = (java.util.function.Supplier) o; print(s.get());", 0, "7"),
            arrayOf<Any>("i7-lambda-loop", "int n = 0; for (int i = 0; i < 20000; i++) { java.util.function.IntSupplier f = () -> i; if (i == 19999) { n = f.getAsInt(); } } print(n);", 0, "19999"),
            // J-8：方法引用按目标身份去重后仍可调用
            arrayOf<Any>("j8-method-ref", "java.util.function.Function<String,String> f = String::toUpperCase; String r = \"\"; for (int i = 0; i < 300; i++) { java.util.function.Function<String,String> g = String::toUpperCase; r = g.apply(\"a\"); } print(r + f.apply(\"b\"));", 0, "AB"),
            arrayOf<Any>("i7-lambda-list", "java.util.List l = new java.util.ArrayList(); l.add((java.util.function.Supplier) () -> 8); java.util.function.Supplier s = (java.util.function.Supplier) l.get(0); print(s.get());", 0, "8"),
            arrayOf<Any>("i5-nested-eval-stmt", "int a = 1; this.eval(\"int z = 9;\"); print(a + 1);", 0, "2"),
            // J-6：循环里对类字面量 / Java 对象反复加锁，局部引用不累积
            arrayOf<Any>("fix-j6-lock-class-loop", "Object lk = new Object(); int n = 0; for (int i = 0; i < 1000; i++) { synchronized (String.class) { n++; } synchronized (lk) { n++; } } print(n);", 0, "2000"),
            // J-7：目标偏移加长度回绕后不再 panic，交回 JVM 抛越界异常
            arrayOf<Any>("fix-j7-arraycopy-wrap", "int[] a = new int[3]; int[] b = new int[2]; System.arraycopy(a, 0, b, 9223372036854775807L, 2);", 2, "arraycopy"),
            arrayOf<Any>("fix-j7-arraycopy-ok", "int[] a = new int[]{1, 2, 3}; int[] b = new int[3]; System.arraycopy(a, 0, b, 0, 3); b[0] = 9; print(b[0] + \",\" + a[0] + \",\" + b[2]);", 0, "9,1,3"),
            // J-5：lambda / 方法引用经 Java 方法原样返回后仍是可调用的闭包
            arrayOf<Any>("fix-j5-lambda-roundtrip", "fn1 = v -> v + 1; back = java.util.Objects.requireNonNull(fn1); print(back(5));", 0, "6"),
            arrayOf<Any>("fix-j5-methodref-roundtrip", "mr1 = String::valueOf; back2 = java.util.Objects.requireNonNull(mr1); print(back2(42));", 0, "42")
        )) {
            val name = c[0] as String; val src = c[1] as String
            val wantCode = c[2] as Int; val wantOut = c[3] as String
            out.setLength(0); err.setLength(0)
            val code = me.lengyu.rbsh.engine.NativeBsh.eval(handle, src)
            // 预期文本为空时只看返回码；否则输出或错误信息里包含它即可
            val ok = code == wantCode && (wantOut.isEmpty() ||
                out.toString().contains(wantOut) || err.toString().contains(wantOut))
            results.add("$name ok=$ok code=$code out=[${out.toString().trim()}] err=[${err.toString().trim().take(120)}]")
        }
        // L-4：会话没有挂起帧时调用 resume，只应记日志并返回，不能 panic。
        // 要在脚本的调用线程上触发（此时才有 current_session），所以经宿主对象回调。
        me.lengyu.rbsh.engine.NativeBsh.setGlobal(handle, "resumer", ResumeProbe())
        out.setLength(0); err.setLength(0)
        val l4code = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "print(resumer.poke());")
        val l4ok = l4code == 0 && out.toString().contains("resumed")
        results.add("fix-l4-resume-no-frames ok=$l4ok code=$l4code out=[${out.toString().trim()}] err=[${err.toString().trim().take(120)}]")
        // J-10：异常的 toString() 自身抛出时，挂起异常不能留到下一次桥接调用
        me.lengyu.rbsh.engine.NativeBsh.setGlobal(handle, "boom", BoomProbe())
        out.setLength(0); err.setLength(0)
        val j10a = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "try { boom.throwBad(); } catch (e) { print(\"caught \" + (e instanceof java.lang.RuntimeException)); }")
        results.add("fix-j10-tostring-throws-caught ok=${j10a == 0 && out.toString().contains("caught true")} code=$j10a out=[${out.toString().trim()}] err=[${err.toString().trim().take(120)}]")
        out.setLength(0); err.setLength(0)
        val j10b = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "boom.throwBad();")
        out.setLength(0); err.setLength(0)
        val j10c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "print(java.lang.Integer.MAX_VALUE);")
        results.add("fix-j10-tostring-throws-uncaught ok=${j10b == 2 && j10c == 0 && out.toString().contains("2147483647")} code=$j10b next=$j10c out=[${out.toString().trim()}] err=[${err.toString().trim().take(120)}]")
        // L-5：`[timing]` 日志默认不写，宿主打开开关后才写（条数在 logcat 里核对）
        me.lengyu.rbsh.engine.NativeBsh.timingLog = true
        out.setLength(0); err.setLength(0)
        val l5 = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "print(\"timing-on\");")
        me.lengyu.rbsh.engine.NativeBsh.timingLog = false
        results.add("fix-l5-timing-switch ok=${l5 == 0 && out.toString().contains("timing-on")} code=$l5 out=[${out.toString().trim()}]")
        // J-10：Java 返回的 byte / short 回传时要匹配到窄类型重载，参与运算后提升为 int
        me.lengyu.rbsh.engine.NativeBsh.setGlobal(handle, "narrow", NarrowProbe())
        val j10d = arrayOf(
            "print(narrow.f(narrow.byteValue()));" to "byte",
            "print(narrow.f(narrow.shortValue()));" to "short",
            "print(narrow.f(narrow.byteValue() + 1));" to "int",
            "print(narrow.f(java.lang.Byte.parseByte(\"5\")));" to "byte",
            "byte nb = 3; print(narrow.f(nb));" to "byte",
            "print(narrow.f(7));" to "int",
            "print(narrow.f((byte) 5) + \" \" + narrow.f((short) 5));" to "byte short",
            "sb = narrow.shortValue(); sb += 1; print(narrow.f(sb) + \" \" + sb);" to "int 7",
            "print((byte) 300 + \" \" + (byte) 1.5 + \" \" + narrow.byteValue() % 3);" to "44 1 2"
        )
        for ((script, want) in j10d) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().lines().firstOrNull() ?: ""
            results.add("fix-j10-narrow-overload want=[$want] ok=${c == 0 && o == want} code=$c out=[$o] err=[${err.toString().trim().take(120)}]")
        }
        // J-11：热路径耗时（毫秒），用于修复前后对比
        val perf = arrayOf(
            "perf-instanceof" to "Object po = \"abc\"; long t0 = System.nanoTime(); for (int i = 0; i < 100000; i++) { boolean b = po instanceof String; } print((System.nanoTime() - t0) / 1000000);",
            "perf-catch" to "long t0 = System.nanoTime(); for (int i = 0; i < 10000; i++) { try { throw new IllegalStateException(\"x\"); } catch (IllegalArgumentException e) { } catch (RuntimeException e) { } } print((System.nanoTime() - t0) / 1000000);",
            "perf-loop" to "long t0 = System.nanoTime(); for (int i = 0; i < 100000; i++) { } print((System.nanoTime() - t0) / 1000000);",
            "perf-static" to "long t0 = System.nanoTime(); for (int i = 0; i < 30000; i++) { java.lang.Math.max(i, 3); } print((System.nanoTime() - t0) / 1000000);",
            "perf-bridge-static" to "import java.util.Objects; Object po = \"abc\"; long t0 = System.nanoTime(); for (int i = 0; i < 90000; i++) { Objects.isNull(po); } print((System.nanoTime() - t0) / 1000000);",
            "perf-scriptcall" to "int f11(int x) { return x; } long t0 = System.nanoTime(); for (int i = 0; i < 90000; i++) { f11(i); } print((System.nanoTime() - t0) / 1000000);",
            "perf-methodref" to "long t0 = System.nanoTime(); for (int i = 0; i < 10000; i++) { mr11 = String::valueOf; } print((System.nanoTime() - t0) / 1000000);"
        )
        for ((name, script) in perf) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            results.add("$name ok=${c == 0} code=$c out=[${out.toString().trim()}] err=[${err.toString().trim().take(120)}]")
        }
        // 性能 2.1 / 2.6：装箱改走 valueOf、桥接上下文按需拼接后，值与报错文案不变
        val pf21 = arrayOf(
            "import java.util.ArrayList; ArrayList<Integer> pfL = new ArrayList<>(); for (int i = 0; i < 256; i++) pfL.add(i); int pfS = 0; for (int i = 0; i < 256; i++) pfS += pfL.get(i); print(pfS + \" \" + pfL.get(5) + \" \" + pfL.get(200) + \" \" + pfL.contains(42) + \" \" + (pfL.get(7) == Integer.valueOf(7)) + \" \" + (System.identityHashCode(pfL.get(7)) == System.identityHashCode(Integer.valueOf(7))));" to "32640 5 200 true true true",
            "print(String.valueOf(true) + \"|\" + String.valueOf('a') + \"|\" + String.valueOf(5L) + \"|\" + String.valueOf(2.5) + \"|\" + String.valueOf(3.0f) + \"|\" + String.valueOf(3000000000L) + \"|\" + String.valueOf((byte) 7) + \"|\" + String.valueOf((short) 9));" to "true|a|5|2.5|3.0|3000000000|7|9",
            "import java.util.ArrayList; ArrayList<Integer> pfL2 = new ArrayList<>(); for (int i = 0; i < 256; i++) pfL2.add(i); long pfT = System.nanoTime(); for (int i = 0; i < 60000; i++) { pfL2.get(i & 255); } print((System.nanoTime() - pfT) / 1000000);" to "<timing>",
            "import java.util.ArrayList; ArrayList<Integer> pfL3 = new ArrayList<>(); pfL3.get(5);" to "<java.lang.IndexOutOfBoundsException: Index 5 out of bounds for length 0",
            "java.lang.Integer.parseInt(\"x\");" to "<java.lang.NumberFormatException: For input string: \"x\""
        )
        for ((script, want) in pf21) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().lines().firstOrNull() ?: ""
            val ok = if (want == "<timing>") c == 0 else if (want.startsWith("<")) c != 0 && err.toString().contains(want.substring(1)) else c == 0 && o == want
            results.add("perf-box-ctx want=[$want] ok=$ok code=$c out=[$o] err=[${err.toString().trim().take(160)}]")
        }
        // 性能 2.4 / 2.5：字符串值读写的正确性，以及字符串读取、传参、递归调用的耗时（毫秒）
        val pf24 = arrayOf(
            "String p24a = \"ab\"; String p24b = p24a; p24a = \"cd\"; print(p24b + p24a + p24b.equals(p24a) + p24b.equals(\"ab\") + (p24a + 1 + 'c').length() + (p24a + \"\").length() + p24a.toUpperCase() + \" \".isBlank());" to "abcdfalsetrue42CDtrue",
            "p24b += \"ef\"; p24b += p24a; print(p24b + \" \" + (p24b == \"abcdefcd\") + \" \" + p24b.equals(\"abcdefcd\") + \" \" + switch (p24a) { case \"cd\" -> 1; default -> 2; });" to "abefcd false false 1",
            "String sr24 = \"abc\"; int sn24 = 0; long t0 = System.nanoTime(); for (int i = 0; i < 300000; i++) { sn24 += sr24.length() + sr24.length(); } print(sn24 + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>",
            "String sq24 = \"abc\"; int sn2 = 0; long t0 = System.nanoTime(); for (int i = 0; i < 300000; i++) { sq24 = sr24; sn2 += sq24.length(); } print(sn2 + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>",
            "int sp24(String a, String b, String c) { return a.length() + b.length() + c.length(); } int spn = 0; long t0 = System.nanoTime(); for (int i = 0; i < 200000; i++) { spn += sp24(sr24, sr24, \"x\"); } print(spn + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>",
            "int fib24(int n) { return n < 2 ? n : fib24(n - 1) + fib24(n - 2); } long t0 = System.nanoTime(); int fr = fib24(24); print(fr + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>"
        )
        for ((script, want) in pf24) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().lines().firstOrNull() ?: ""
            val ok = if (want == "<timing>") c == 0 else c == 0 && o == want
            results.add("perf-str-rc want=[$want] ok=$ok code=$c out=[$o] err=[${err.toString().trim().take(160)}]")
        }
        // 性能 2.2：返回值分类随调用一并返回，各类型（实例/静态调用、构造、字段、null、数组、异常）的转换结果
        val rt22 = arrayOf(
            "import java.util.ArrayList; ArrayList<Integer> l = new ArrayList<>(); l.add(7); print(l.get(0) + l.size() + l.get(0).getClass().getSimpleName() + (l.get(0) + 1L));" to "8Integer8",
            "print(Long.valueOf(5L) + \" \" + Double.valueOf(2.5) + \" \" + Boolean.TRUE + \" \" + Character.valueOf('c') + \" \" + Byte.valueOf((byte) 2) + \" \" + Short.valueOf((short) 3) + \" \" + Integer.MAX_VALUE);" to "5 2.5 true c 2 3 2147483647",
            "import java.util.HashMap; HashMap m = new HashMap(); m.put(\"k\", \"v\"); print(m.get(\"x\") + \" \" + m.get(\"k\") + \" \" + android.os.Build.VERSION.SDK_INT.getClass().getSimpleName() + \" \" + (android.os.Build.VERSION.SDK_INT > 0));" to "null v Integer true",
            "StringBuilder sb = new StringBuilder(\"a\"); sb.append(\"b\"); print(sb.append(1).toString() + \" \" + sb.getClass().getName() + \" \" + Integer.valueOf(9).toString());" to "ab1 java.lang.StringBuilder 9",
            "import java.util.Arrays; int[] a = {1, 2}; String[] s = {\"x\"}; print(Arrays.toString(a) + Arrays.toString(s) + a.length + s.length);" to "[1, 2][x]21",
            "new java.util.ArrayList<Integer>().get(3);" to "<Index 3 out of bounds",
            "import java.util.ArrayList; ArrayList<Integer> lg22 = new ArrayList<>(); lg22.add(7); long t0 = System.nanoTime(); int n22 = 0; for (int i = 0; i < 300000; i++) { n22 += lg22.get(0); } print(n22 + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>",
            // 2.12：闭包与 AST 共享函数体；捕获变量、循环里反复求值
            "int p22 = 1; java.util.function.IntSupplier s22 = () -> p22 + 1; p22 = 5; print(s22.getAsInt());" to "6",
            "long t0 = System.nanoTime(); int n22 = 0; for (int i = 0; i < 10000; i++) { Runnable r22 = () -> { }; n22++; } print(n22 + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>",
            "long t0 = System.nanoTime(); int m22 = 0; for (int i = 0; i < 10000; i++) { java.util.function.IntSupplier r22 = () -> i; m22 += r22.getAsInt(); } print(m22 + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>"
        )
        for ((script, want) in rt22) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().lines().firstOrNull() ?: ""
            val ok = if (want == "<timing>") c == 0 else if (want.startsWith("<")) c != 0 && err.toString().contains(want.substring(1)) else c == 0 && o == want
            results.add("perf-ret-rc want=[$want] ok=$ok code=$c out=[$o] err=[${err.toString().trim().take(160)}]")
        }
        // 正确性 3.3（作用域槽位）/ 2.10（对象数组回读）
        val c33 = arrayOf(
            "int g33(float f, int... rest) { float x = f; x = 1; return (int) x + rest.length; } print(g33(2.9f) + \" \" + g33(1, 2, 3) + \" \" + g33(1, new int[]{2, 3}));" to "1 3 3",
            "int h33() { int a = 1, b = 2, c = 3, d = 4, e = 5, f = 6, g = 7, h = 8; a++; h += a; return a + b + c + d + e + f + g + h; } print(h33());" to "39",
            "float f33 = 0; f33 = 1; print(f33 == 1);" to "true",
            "int k33(int n) { int acc = 0; for (int i = 0; i < 10; i++) { int t = i * n; acc += t; } return acc; } print(k33(3));" to "135",
            "import java.util.Arrays; Integer[] o33 = {3, 1, 2}; Arrays.sort(o33); print(o33[0] + \"\" + o33[2]); Object[] p33 = new Object[3]; Arrays.fill(p33, \"z\"); print(p33[1]); String[] s33 = {\"a\", \"b\"}; String[] d33 = new String[2]; System.arraycopy(s33, 0, d33, 0, 2); print(d33[1]);" to "13|z|b",
            "byte[] b33 = new byte[4]; new java.security.SecureRandom().nextBytes(b33); int nz33 = 0; for (byte x : b33) { if (x != 0) nz33++; } print(nz33 > 0);" to "true",
            "String.join(\"-\", new Object[]{\"a\", \"b\"});" to "<incompatible types",
            "import java.util.ArrayList; ArrayList<String> al33 = new ArrayList<>(); al33.add(\"q\"); Object[] ta33 = al33.toArray(new String[4]); print(ta33.length + \" \" + ta33[0] + \" \" + ta33[1]);" to "4 q null"
        )
        for ((script, want) in c33) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().replace('\n', '|')
            val ok = if (want.startsWith("<")) c != 0 && err.toString().contains(want.substring(1)) else c == 0 && o == want
            results.add("scope33 want=[$want] ok=$ok code=$c out=[$o] err=[${err.toString().trim().take(160)}]")
        }
        // 正确性 3.2：StringBuilder / List / Integer.valueOf 直接走缓存的方法 ID
        val f32 = arrayOf(
            "StringBuilder s32 = new StringBuilder(\"a\"); s32.append(\"b\"); s32.append(1); s32.append(5000000000L); s32.append('c'); s32.append(true); s32.append(2.5); s32.append((float) 1.5); s32.append(new Object()); s32.append(1L << 40); print(s32.toString().substring(0, 14) + \" \" + s32.toString().endsWith(\"1099511627776\") + \" \" + s32.indexOf(\"2.51.5\") + \" \" + s32.getClass().getName());" to "ab15000000000c true 18 java.lang.StringBuilder",
            "char[] ch32 = {'x', 'y'}; StringBuilder c32 = new StringBuilder(8); c32.append(ch32).append(1); print(c32.toString() + \" \" + c32.append((byte) 2) + \" \" + c32.append((short) 3));" to "xy1 xy12 xy123",
            "import java.util.ArrayList; ArrayList<String> l32 = new ArrayList<>(); l32.add(\"x\"); l32.add(\"y\"); print(l32.size() + \" \" + l32.isEmpty() + \" \" + l32.get(1) + \" \" + l32.getClass().getSimpleName()); l32.set(0, \"z\"); l32.add(2, \"w\"); print(l32.get(0) + \" \" + l32.indexOf(\"y\") + \" \" + l32.get(2) + \" \" + l32.size());" to "2 false y ArrayList|z 1 w 3",
            "import java.util.ArrayList; import java.util.LinkedList; ArrayList<Integer> li32 = new ArrayList<>(); li32.add(5); LinkedList<String> ll32 = new LinkedList<>(); ll32.add(\"p\"); print(li32.get(0) + 1 + \" \" + li32.get(0).getClass().getSimpleName() + \" \" + java.util.Arrays.asList(\"a\", \"b\").get(0) + \" \" + ll32.size() + \" \" + java.util.Collections.emptyList().isEmpty());" to "6 Integer a 1 true",
            "import java.util.ArrayList; ArrayList<Integer> le32 = new ArrayList<>(); le32.get(5);" to "<Index 5 out of bounds",
            "Object x32 = Long.valueOf(7L); print(x32.getClass().getName() + \" \" + (x32 instanceof Long) + \" \" + x32.getClass().getSimpleName() + \" \" + Long.valueOf(7L).longValue() + \" \" + (Long.valueOf(7L) + 1) + \" \" + (Integer.valueOf(7) + 1) + \" \" + Long.valueOf(7L).intValue());" to "java.lang.Long true Long 7 8 8 7",
            "StringBuilder b32 = new StringBuilder(); long t0 = System.nanoTime(); for (int i = 0; i < 30000; i++) { b32.append(\"x\"); b32.setLength(0); } print((System.nanoTime() - t0) / 1000000);" to "<timing>",
            "import java.util.ArrayList; ArrayList<String> la32 = new ArrayList<>(); long t0 = System.nanoTime(); for (int i = 0; i < 30000; i++) { la32.clear(); la32.add(\"x\"); la32.add(\"y\"); } print(la32.size() + \" \" + (System.nanoTime() - t0) / 1000000);" to "<timing>"
        )
        for ((script, want) in f32) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().replace('\n', '|')
            val ok = if (want == "<timing>") c == 0 else if (want.startsWith("<")) c != 0 && err.toString().contains(want.substring(1)) else c == 0 && o == want
            results.add("perf-fast32 want=[$want] ok=$ok code=$c out=[$o] err=[${err.toString().trim().take(160)}]")
        }
        // 性能 2.3：Java 返回对象存进变量时的耗时（毫秒），各跑两次看稳定性
        val ht23 = listOf(
            "perf-ht-new" to "long t23 = System.nanoTime(); for (int i = 0; i < 200000; i++) { Object o = new Object(); } print((System.nanoTime() - t23) / 1000000);",
            "perf-ht-get" to "import java.util.ArrayList; ArrayList<Object> ht23 = new ArrayList<>(); ht23.add(new Object()); long t23 = System.nanoTime(); for (int i = 0; i < 200000; i++) { Object o = ht23.get(0); } print((System.nanoTime() - t23) / 1000000);"
        )
        for (round in 1..2) {
            for ((name, script) in ht23) {
                out.setLength(0); err.setLength(0)
                val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
                results.add("$name-$round ok=${c == 0} code=$c out=[${out.toString().trim()}] err=[${err.toString().trim().take(160)}]")
            }
        }
        // P-13：省略返回类型的方法带类型形参、`sealed` / `yield` 作普通名字、十六进制浮点的报错
        val p13 = arrayOf(
            "add13(int a, int b) { return a + b; } print(add13(2, 3));" to "5",
            "<T> addg13(T a) { return a; } print(addg13(7));" to "7",
            "sealed = 1; print(sealed);" to "1",
            "int yield(int x) { return x + 1; } print(yield(1));" to "2",
            "int ys13 = switch (1) { case 1: yield 10; default: yield 20; }; print(ys13);" to "10",
            // `yield` 和 `(` 之间有空白（含注释）时是 yield 语句，紧跟才是方法调用
            "int ysp13 = switch (2) { case 1: yield (10); default: yield /*c*/ (30); }; print(ysp13);" to "30",
            "yield (1);" to "<error>",
            "print(yield(1));" to "2"
        )
        for ((script, want) in p13) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().lines().firstOrNull() ?: ""
            results.add("fix-p13 want=[$want] ok=${if (want == "<error>") c != 0 else c == 0 && o == want} code=$c out=[$o] err=[${err.toString().trim().take(120)}]")
        }
        out.setLength(0); err.setLength(0)
        val hx = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "int hx13 = 0x1p3;")
        results.add("fix-p13-hex-float ok=${hx != 0 && err.toString().contains("hexadecimal floating-point literals are not supported")} code=$hx err=[${err.toString().trim().take(120)}]")
        // J-11：大的基本类型数组不展开成脚本数组，保持为 Java 数组本身
        val j11lazy = arrayOf(
            "String s11 = new String(new char[5000]).replace('\\0', 'a'); byte[] cp = s11.getBytes(); cp[20] = 66; int cnt = 0; for (byte b : cp) cnt++; print(cp.length + \" \" + cp[0] + \" \" + cp[20] + \" \" + (cp instanceof byte[]) + \" \" + cnt + \" \" + cp.getClass().getSimpleName());" to "5000 97 66 true 5000 byte[]"
        )
        for ((script, want) in j11lazy) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().lines().firstOrNull() ?: ""
            results.add("fix-j11-lazy-array want=[$want] ok=${c == 0 && o == want} code=$c out=[$o] err=[${err.toString().trim().take(120)}]")
        }
        out.setLength(0); err.setLength(0)
        val j11b = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "print(cp[5000]);")
        results.add("fix-j11-lazy-bounds ok=${j11b != 0 && err.toString().contains("ArrayIndexOutOfBoundsException: Index 5000 out of bounds for length 5000")} code=$j11b err=[${err.toString().trim().take(120)}]")
        // 其余基本类型数组、对象数组的懒加载读写
        val j11more = arrayOf(
            "char[] ca11 = new String(new char[5000]).replace('\\0', 'x').toCharArray(); ca11[3] = 'y'; double[] da11 = new double[5000]; da11[7] = 2.5; boolean[] ba11 = new boolean[5000]; ba11[9] = true; String[] oa11 = new String[5000]; oa11[1] = \"s\"; print(ca11[3] + \" \" + ca11.length + \" \" + da11[7] + \" \" + ba11[9] + \" \" + oa11[1] + \" \" + (ca11 instanceof char[]) + (da11 instanceof double[]) + (ba11 instanceof boolean[]) + (oa11 instanceof String[]));" to "y 5000 2.5 true s truetruetruetrue",
            "int o20 = cp[20]; cp[20] = 70; print(o20 + \" \" + cp[20]);" to "66 70",
            "int cnt11 = 0; for (byte b11 : cp) cnt11 += (b11 == 70 ? 1 : 0); print(cnt11);" to "1",
            "byte[] sb = new byte[3]; sb[1] = 7; byte[] cb = java.util.Arrays.copyOf(sb, 3); cb[2] = 9; print(cb.length + \" \" + cb[1] + \" \" + cb[2] + \" \" + cb.getClass().getSimpleName());" to "3 7 9 byte[]"
        )
        for ((script, want) in j11more) {
            out.setLength(0); err.setLength(0)
            val c = me.lengyu.rbsh.engine.NativeBsh.eval(handle, script)
            val o = out.toString().trim().lines().firstOrNull() ?: ""
            results.add("fix-j11-lazy-more want=[$want] ok=${c == 0 && o == want} code=$c out=[$o] err=[${err.toString().trim().take(120)}]")
        }
        out.setLength(0); err.setLength(0)
        val j11d = me.lengyu.rbsh.engine.NativeBsh.eval(handle, "String[] sa11 = new String[5000]; sa11[0] = Integer.valueOf(1);")
        results.add("fix-j11-lazy-store ok=${j11d != 0 && err.toString().contains("ArrayStoreException")} code=$j11d err=[${err.toString().trim().take(120)}]")
        // L-6：setGlobal 的转换失败要回报宿主 onError，并写 logcat
        val selfArr = arrayOfNulls<Any>(1)
        selfArr[0] = selfArr
        out.setLength(0); err.setLength(0)
        val l6 = me.lengyu.rbsh.engine.NativeBsh.setGlobal(handle, "badArr", selfArr)
        results.add("fix-l6-setglobal-error ok=${l6 != 0 && err.toString().contains("setGlobal(\"badArr\") failed: array nesting too deep")} code=$l6 err=[${err.toString().trim().take(160)}]")
        me.lengyu.rbsh.engine.NativeBsh.destroy(handle)
        val passed = results.count { it.contains("ok=true") }
        return results.joinToString("\n") + "\nROUND2 ${if (passed == results.size) "PASS" else "FAIL"} ($passed/${results.size})"
    }

    /** L-4 用：在脚本线程上直接调一次没有配对挂起帧的 resume。 */
    private class ResumeProbe {
        fun poke(): String {
            me.lengyu.rbsh.engine.NativeBsh.nativeResume()
            return "resumed"
        }
    }

    /** J-10 用：抛出一个 `toString()` 自己会抛错的异常。 */
    private class BadToStringThrowable : java.lang.RuntimeException("boom-msg") {
        override fun toString(): String = throw IllegalStateException("toString failed")
    }

    private class BoomProbe {
        fun throwBad(): Unit = throw BadToStringThrowable()
    }

    /** J-10 用：`byte` / `short` / `int` 三个重载，用来确认回传时的实参类型。 */
    private class NarrowProbe {
        fun f(b: Byte): String = "byte"
        fun f(s: Short): String = "short"
        fun f(i: Int): String = "int"
        fun byteValue(): Byte = 5
        fun shortValue(): Short = 6
    }

    private data class Case(
        val name: String,
        val markers: List<String>,
        val script: String,
        /** 期望抛错时填错误片段；此时要求脚本失败且闭包体没被执行。 */
        val expectErr: String? = null,
        /** 同一会话的第二轮 eval 脚本（成功时执行），用于跨 eval 注册表用例。 */
        val second: String? = null,
        /** eval 成功后由宿主直接调用的顶层函数名，模拟插件菜单「重跑」。 */
        val invoke: String? = null,
        /** eval 之前向会话注入脚本要用的宿主对象。 */
        val setup: ((BshEngine) -> Unit)? = null,
    )

    private companion object {
        val CASES = listOf(
            // 1：抽象类 + void 多参
            Case(
                "case1-viewoutline",
                listOf("outline"),
                """
                ViewOutlineProvider p = new ViewOutlineProvider() {
                    void getOutline(View v, Outline o) {
                        print("outline");
                    }
                };
                p.getOutline(null, new Outline());
                """.trimIndent()
            ),
            // 2：无参 void + 父类构造期回调
            Case(
                "case2-timertask",
                listOf("run"),
                """
                TimerTask t = new TimerTask() {
                    void run() {
                        print("run");
                    }
                };
                t.run();
                """.trimIndent()
            ),
            // 3：抽象方法 + 两个引用参数
            Case(
                "case3-receiver",
                listOf("receive"),
                """
                BroadcastReceiver r = new BroadcastReceiver() {
                    void onReceive(Context c, Intent i) {
                        print("receive");
                    }
                };
                r.onReceive(null, null);
                """.trimIndent()
            ),
            // 4（P1）：非 void 返回值 + 多方法
            Case(
                "case4-drawable",
                listOf("255"),
                """
                android.graphics.drawable.Drawable d = new android.graphics.drawable.Drawable() {
                    void draw(android.graphics.Canvas c) {}
                    void setAlpha(int a) {}
                    int getOpacity() { return 255; }
                };
                d.setAlpha(128);
                print(d.getOpacity());
                """.trimIndent()
            ),
            // 8（P1）：带参构造器
            Case(
                "case8-baos",
                listOf("closed"),
                """
                java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream(64) {
                    void close() { print("closed"); }
                };
                out.write(65);
                out.close();
                """.trimIndent()
            ),
            // Bug 1：getInterface 生成的代理要能回调到脚本函数，且函数体里的 `this` 可用
            Case(
                "bug1-getinterface",
                listOf("proxy-ok:7"),
                """
                int hits = 7;
                void run() {
                    print("proxy-ok:" + this.hits);
                }
                Object r = this.getInterface(java.lang.Runnable.class);
                ((java.lang.Runnable) r).run();
                """.trimIndent()
            ),
            // lambda 语义（对标 bsh）：声明成接口 → 赋值期变成代理；getClass/toString 正常
            Case(
                "lambda-declared-runnable",
                listOf("ran", "/true"),
                """
                java.lang.Runnable r = () -> { print("ran"); };
                r.run();
                print("/" + (r.getClass() != null));
                """.trimIndent()
            ),
            // lambda 语义（对标 bsh）：声明成 Object → 保持原始 lambda，toString 同 BshLambda
            Case(
                "lambda-raw-object",
                listOf("<lambda: ()>", "LambdaHandle", "/true"),
                """
                Object o = () -> { print("HIJACKED"); };
                print(o.toString());
                print(o.getClass().getSimpleName());
                print("/" + o.equals(o));
                """.trimIndent()
            ),
            // lambda 语义：形参类型保留下来的意义 —— 强类型绑定
            Case(
                "lambda-typed-param",
                listOf("42"),
                """
                java.util.function.IntUnaryOperator op = (int a) -> a + 1;
                print(op.applyAsInt(41));
                """.trimIndent()
            ),
            // lambda 语义：重载解析按函数式接口的 arity 淘汰不匹配的候选
            Case(
                "lambda-overload-arity",
                listOf("bifunction"),
                """
                void pick(java.util.function.Function f) { print("function"); }
                void pick(java.util.function.BiFunction b) { print("bifunction"); }
                pick((x, y) -> "v");
                """.trimIndent()
            ),
            // lambda 语义（对标 bsh）：cast 到函数式接口要转成真实实现
            Case(
                "lambda-cast",
                listOf("cast-ok"),
                """
                Object raw = () -> { print("cast-ok"); };
                java.lang.Runnable r = (java.lang.Runnable) raw;
                r.run();
                """.trimIndent()
            ),
            // lambda 语义（对标 bsh）：instanceof 按函数式接口的抽象方法个数判定
            Case(
                "lambda-instanceof",
                listOf("/true", "|false"),
                """
                Object o = () -> { print("HIJACKED"); };
                print("/" + (o instanceof java.lang.Runnable));
                print("|" + (o instanceof java.lang.String));
                """.trimIndent()
            ),
            // lambda 语义（对标 bsh）：转换不了的声明类型必须抛错，不能静默留原始 lambda
            Case(
                "lambda-assign-mismatch",
                emptyList(),
                """
                String s = () -> { print("HIJACKED"); };
                print(s);
                """.trimIndent(),
                expectErr = "This lambda can't be converted to java.lang.String"
            ),
            // lambda 语义：闭包体抛出的错误必须穿透到调用方
            Case(
                "lambda-throw-propagates",
                emptyList(),
                """
                void boom() { throw new RuntimeException("boom-from-lambda"); }
                java.lang.Runnable r = () -> boom();
                r.run();
                """.trimIndent(),
                expectErr = "boom-from-lambda"
            ),
            // lambda 语义（对标 bsh）：成员调用不能执行闭包体
            Case(
                "lambda-no-hijack",
                listOf("<lambda: ()>"),
                """
                Object o = () -> { print("HIJACKED"); };
                print(o.toString());
                o.run();
                """.trimIndent(),
                expectErr = "Method run() not found in class'me.lengyu.rbsh.engine.LambdaHandle'"
            ),
            // ───── 0.2.2 缺陷清单修复回归 ─────
            // B-1：eval#1 注册的回调，eval#2 之后必须仍然可用（热重载场景）
            Case(
                "fix-b1-cross-eval",
                listOf("b1-alive"),
                """
                java.lang.Runnable r = () -> { print("b1-alive"); };
                """.trimIndent(),
                second = "r.run();"
            ),
            // B-2：赋值求值顺序对齐 Java——左值先于右值完整求值
            Case(
                "fix-b2-assign-order",
                listOf("1/0"),
                """
                int[] a = new int[3];
                int i = 0;
                a[i++] = i;
                print(a[0] + "/" + a[1]);
                """.trimIndent()
            ),
            // B-2：OpAssign 的下标只求值一次
            Case(
                "fix-b2-opassign-once",
                listOf("1/5"),
                """
                int calls = 0;
                int[] a = new int[2];
                int idx() { calls++; return 1; }
                a[idx()] += 5;
                print(calls + "/" + a[1]);
                """.trimIndent()
            ),
            // B-3：varargs 传预构造数组整传，不再重包一层
            Case(
                "fix-b3-varargs-array",
                listOf("6"),
                """
                int sum(int... xs) { int s = 0; for (x : xs) s += x; return s; }
                int[] a = {1, 2, 3};
                print(sum(a));
                """.trimIndent()
            ),
            // B-4：闭包体内对方法局部变量的累加要保留（连续两次回调递增）
            Case(
                "fix-b4-closure-writeback",
                listOf("c=1", "c=2"),
                """
                java.lang.Runnable make() {
                    int c = 0;
                    java.lang.Runnable r = () -> { c++; print("c=" + c); };
                    return r;
                }
                java.lang.Runnable r = make();
                r.run();
                r.run();
                """.trimIndent()
            ),
            // A-1：自引用数组 print 不再栈溢出，超限输出 [...]
            Case(
                "fix-a1-display-cycle",
                listOf("[...]"),
                """
                Object[] a = new Object[1];
                a[0] = a;
                print(a);
                """.trimIndent()
            ),
            // A-2：遍历 600 个元素的 Java 集合不再耗尽 JNI 局部引用表（旧实现直接 abort）
            Case(
                "fix-a2-big-iterate",
                listOf("n=600"),
                """
                java.util.ArrayList big = new java.util.ArrayList();
                for (i = 0; i < 600; i++) big.add(i);
                int t = 0;
                for (x : big) t++;
                print("n=" + t);
                """.trimIndent()
            ),
            // D-2：字符串负索引对齐 Java 抛越界，不再夹成首字符
            Case(
                "fix-d2-negative-index",
                emptyList(),
                """
                String s = "abc";
                print(s[-1]);
                """.trimIndent(),
                expectErr = "StringIndexOutOfBoundsException"
            ),
            // ───── 0.2.3 缺陷清单修复回归 ─────
            // B-5：int 实参必须选中 f(int)（精确），long 实参选中 f(long)（拓宽）
            Case(
                "fix-b5-widening",
                listOf("int", "/long"),
                """
                print(overload.pick(1));
                print("/" + overload.pick(1L));
                """.trimIndent(),
                setup = { it.setGlobal("overload", OverloadProbe()) }
            ),
            // B-5：double 实参不能收窄进 f(int)，应明确报「找不到方法」而不是截断成 1
            Case(
                "fix-b5-no-narrowing",
                emptyList(),
                """
                print(overload.narrow(1.5));
                """.trimIndent(),
                expectErr = "not found in class",
                setup = { it.setGlobal("overload", OverloadProbe()) }
            ),
            // C-3：接口 default 方法落到接口默认实现；hashCode/toString 不再查脚本
            Case(
                "fix-c3-default-method",
                listOf("true", "/true", "/script", "/eq=true"),
                """
                boolean test(Object o) { return true; }
                Object p = this.getInterface(java.util.function.Predicate.class);
                java.util.function.Predicate pred = (java.util.function.Predicate) p;
                print(pred.test("a"));
                print("/" + pred.and(o -> true).test("b"));
                print("/" + (pred.hashCode() == pred.hashCode()));
                print("/" + pred.toString());
                print("/eq=" + pred.equals(pred));
                """.trimIndent()
            ),
            // D-1：synchronized 块内调 ui() —— 脚本线程持 monitor 等主线程，
            // 主线程回调再进同一会话。ui() 必须已放闸/摘帧，否则两边互等 10s。
            Case(
                "fix-d1-sync-ui",
                listOf("in-ui", "done"),
                """
                Object lock = new Object();
                synchronized (lock) {
                    uiHelper.post(() -> { print("in-ui"); });
                }
                print("done");
                """.trimIndent(),
                setup = { it.setGlobal("uiHelper", UiHelper) }
            ),
            // 宿主直接 callFunction 顶层函数（插件菜单「重跑」）：函数体里的 this 必须可用，
            // 否则 this_stack 为空 → "this is only available at script top level"。
            Case(
                "fix-rerun-callfunction-this",
                listOf("this-ok"),
                """
                void probeThis() {
                    Object p = this.getInterface(java.lang.Runnable.class);
                    print(p == null ? "bad" : "this-ok");
                }
                """.trimIndent(),
                invoke = "probeThis"
            ),
            // ───── 0.2.4 匿名类修复回归 ─────
            // P1-1：同名重载按参数个数分别命中（键为 name#arity）。
            // add(Object) 一参返回 boolean，add(int,Object) 两参返回 void，
            // 旧实现共用裸方法名，后注册的那个会覆盖前一个。
            Case(
                "fix-p11-overload-arity",
                listOf("one", "two"),
                """
                java.util.ArrayList list = new java.util.ArrayList() {
                    boolean add(Object o) { print("one"); return true; }
                    void add(int i, Object o) { print("two"); }
                };
                list.add("x");
                list.add(0, "y");
                """.trimIndent()
            ),
            // P1-2：继承链原本止步于 Any/Object，toString/equals/hashCode 收不到声明，
            // 脚本重写后既不生效也不报错。
            Case(
                "fix-p12-object-methods",
                listOf("anon-ok", "/42", "/true"),
                """
                java.lang.Thread t = new java.lang.Thread() {
                    String toString() { return "anon-ok"; }
                    boolean equals(Object o) { return true; }
                    int hashCode() { return 42; }
                };
                print(String.valueOf(t));
                print("/" + t.hashCode());
                print("/" + t.equals(t));
                """.trimIndent()
            ),
            // P1-3：父类有包私有抽象方法时，生成类（rbsh.gen 包）实现不了，
            // 必须在生成期报错并提示改用宿主转接函数，而不是运行期 AbstractMethodError。
            Case(
                "fix-p13-pkg-private-abstract",
                emptyList(),
                """
                me.lengyu.rbsh.ProbePkgAbstract x = new me.lengyu.rbsh.ProbePkgAbstract() {
                    void hidden() { print("HIJACKED"); }
                };
                """.trimIndent(),
                expectErr = "package-private abstract method"
            ),
            // ───── lambda 代理按 Rust 引用计数回收 ─────
            // LP-1：循环里反复生成代理，不交给 Java 的随帧释放，6 万次不触发全局引用表上限。
            // 只保留并执行最后一个（run() 即视为逃逸，逃逸的代理按设计保留到会话结束）。
            Case(
                "lambda-lp1-60k-in-loop",
                listOf("loop-done:60000:1"),
                """
                int hits = 0;
                int last = -1;
                Runnable keep = null;
                for (int i = 0; i < 60000; i++) {
                    Runnable t = () -> { hits++; };
                    if (i == 59999) { keep = t; }
                    last = i;
                }
                keep.run();
                print("loop-done:" + (last + 1) + ":" + hits);
                """.trimIndent()
            ),
            // LP-2：代理交给 Java（放进 List）并把脚本变量清掉，之后跨 eval 仍能回调。
            Case(
                "lambda-lp2-escaped-to-java",
                listOf("esc-ran"),
                """
                java.lang.Runnable r = () -> { print("esc-ran"); };
                holder.add(r);
                r = null;
                """.trimIndent(),
                second = "((java.lang.Runnable) holder.get(0)).run();",
                setup = { it.setGlobal("holder", java.util.ArrayList<Any>()) }
            ),
            // LP-3：`keep = r` 之后覆盖 r，keep 仍指向原闭包。
            Case(
                "lambda-lp3-keep-alias",
                listOf("keep-ran"),
                """
                java.lang.Runnable r = () -> { print("keep-ran"); };
                java.lang.Runnable keep = r;
                r = () -> { print("other"); };
                keep.run();
                """.trimIndent()
            ),
            // LP-4：代理只被另一个闭包捕获的帧持有，外层作用域结束后仍可用。
            Case(
                "lambda-lp4-captured-by-closure",
                listOf("cap-ran"),
                """
                java.util.function.Supplier make() {
                    Runnable r = () -> { print("cap-ran"); };
                    return () -> r;
                }
                java.util.function.Supplier s = make();
                ((java.lang.Runnable) s.get()).run();
                """.trimIndent()
            ),
            // LP-5：代理被另一个闭包（经自己的帧）持有，外层变量覆盖后仍可用。
            Case(
                "lambda-lp5-captured-after-overwrite",
                listOf("cap-ran"),
                """
                java.lang.Runnable r = () -> { print("cap-ran"); };
                java.util.function.Supplier hold() {
                    java.lang.Runnable saved = r;
                    return () -> saved;
                }
                java.util.function.Supplier s = hold();
                r = () -> { print("other"); };
                ((java.lang.Runnable) s.get()).run();
                """.trimIndent()
            ),
            // LP-6：逃逸到 Java 的闭包在回调里读取同一帧的另一个 lambda，那一帧结束后仍要可用。
            Case(
                "lambda-lp6-escaped-reads-sibling",
                listOf("sib-ran"),
                """
                java.util.List l = new java.util.ArrayList();
                void f(java.util.List list) {
                    java.lang.Runnable r = () -> { print("sib-ran"); };
                    java.lang.Runnable a = () -> { r.run(); };
                    list.add(a);
                }
                f(l);
                ((java.lang.Runnable) l.get(0)).run();
                """.trimIndent()
            ),
            // LP-7：同上，但外层变量持有的是闭包的引用，而不是传给 Java。
            Case(
                "lambda-lp7-outer-alias-reads-sibling",
                listOf("sib-ran"),
                """
                java.lang.Runnable keep = null;
                void f() {
                    java.lang.Runnable r = () -> { print("sib-ran"); };
                    java.lang.Runnable a = () -> { r.run(); };
                    keep = a;
                }
                f();
                keep.run();
                """.trimIndent()
            ),
            // LP-8：6 万个代理全部交给 Java，每个都逃逸；不能溢出、不能崩，最后一个仍可回调。
            Case(
                "lambda-lp8-60k-escaped-in-loop",
                listOf("esc-loop:60000:1"),
                """
                int hits = 0;
                java.util.List list = new java.util.ArrayList();
                for (int i = 0; i < 60000; i++) {
                    Runnable r = () -> { hits++; };
                    list.add(r);
                }
                ((Runnable) list.get(59999)).run();
                print("esc-loop:" + list.size() + ":" + hits);
                """.trimIndent()
            ),
            // LP-9：交给 Java 的代理被回收后，仍被别的闭包持有的那一帧里读到它要能重建。
            Case(
                "lambda-lp9-rebuild-after-gc",
                listOf("rebuild-ran", "rebuild-done"),
                """
                java.util.List list = new java.util.ArrayList();
                Runnable keep = null;
                void f() {
                    Runnable r = () -> { print("rebuild-ran"); };
                    Runnable a = () -> { r.run(); };
                    list.add(r);
                    keep = a;
                }
                f();
                list.clear();
                System.gc();
                """.trimIndent(),
                second = "keep.run(); print(\"rebuild-done\");"
            ),
            // LP-10：Java 一直持有的代理，GC 之后（含跨 eval）仍可回调。
            Case(
                "lambda-lp10-held-by-java-after-gc",
                listOf("held:7", "held:3"),
                """
                java.util.List list = new java.util.ArrayList();
                for (int i = 0; i < 100; i++) {
                    int n = i;
                    Runnable r = () -> { print("held:" + n); };
                    list.add(r);
                }
                System.gc();
                ((Runnable) list.get(7)).run();
                """.trimIndent(),
                second = "((Runnable) list.get(3)).run();"
            ),
            // ───── Java 重载匹配 ─────
            // OL-1：null 实参不能配给基本类型形参，append(null) 走 append(String)。
            Case(
                "overload-ol1-append-null",
                listOf("len:5"),
                """
                java.lang.StringBuilder sb = new java.lang.StringBuilder();
                sb.append(null);
                sb.append("x");
                print("len:" + sb.length());
                """.trimIndent()
            ),
            // OL-2：remove(int) 返回被移除的元素，remove(Object) 返回 boolean（与 Java 一致）。
            Case(
                "overload-ol2-remove-int",
                listOf("elem:b", "rm:true:0"),
                """
                java.util.List<String> list = new java.util.ArrayList<>();
                list.add("a");
                list.add("b");
                String elem = list.remove(1);
                print("elem:" + elem);
                boolean rm = list.remove("a");
                print("rm:" + rm + ":" + list.size());
                """.trimIndent()
            ),
        )
    }
}
