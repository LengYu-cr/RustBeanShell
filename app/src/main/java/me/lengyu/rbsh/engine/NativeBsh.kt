package me.lengyu.rbsh.engine

import java.util.concurrent.locks.ReentrantLock

/**
 * JNI 入口，库名 librbsh.so（后续由 rust2so 构建）。
 *
 * Rust 侧需要实现以下实例方法（Kotlin object 会生成 INSTANCE 单例）：
 *
 * ```
 * Java_me_lengyu_rbsh_engine_NativeBsh_nativeCreate(JNIEnv*, jobject, jobject host): jlong
 * Java_me_lengyu_rbsh_engine_NativeBsh_nativeEval  (JNIEnv*, jobject, jlong handle, jstring script): jint
 * Java_me_lengyu_rbsh_engine_NativeBsh_nativeDestroy(JNIEnv*, jobject, jlong handle): void
 * Java_me_lengyu_rbsh_engine_NativeBsh_nativeLambdaCall(JNIEnv*, jobject,
 *     jlong handle, jlong lambdaId, jstring method, jobjectArray args): jobject
 * ```
 *
 * 约定：
 * - nativeCreate 返回解释器句柄，失败返回 0；
 * - nativeEval 返回 0 表示执行成功，非 0 表示失败（具体错误已通过 host.onError 回调）；
 * - 输出通过 host 回调，引擎不直接持有 Android UI 引用。
 */
internal object NativeBsh {
    private const val LIB_NAME = "rbsh"

    val loadError: String? = try {
        System.loadLibrary(LIB_NAME)
        null
    } catch (t: Throwable) {
        t.message ?: t.javaClass.simpleName
    }

    val isLoaded: Boolean
        get() = loadError == null

    /**
     * 会话闸门：解释器状态（作用域栈、类表、全局变量）只允许一个线程进入。
     *
     * 脚本 lambda 被 Java 回调时可能落在任意线程（UI 事件通常是主线程），
     * 若与 eval 线程同时执行会并发改写同一份状态，实测在 `memcpy` 处 SIGSEGV。
     * 锁是可重入的：同一线程内的嵌套调用（脚本 → Java → 脚本）不受影响。
     */
    private val gate = ReentrantLock()

    /** 串行执行一次 eval。 */
    fun eval(handle: Long, script: String): Int = gate.locked { nativeEval(handle, script) }

    /** 串行执行一次脚本 lambda 回调。 */
    fun lambdaCall(handle: Long, lambdaId: Long, method: String, args: Array<Any?>?): Any? =
        gate.locked { nativeLambdaCall(handle, lambdaId, method, args) }

    /** 串行执行一次脚本对象回调。 */
    fun scriptCall(handle: Long, scriptId: Long, method: String, args: Array<Any?>?): Any? =
        gate.locked { nativeScriptCall(handle, scriptId, method, args) }

    /** 注入顶层变量：脚本里直接按名字读，等价于 BeanShell 的 `interpreter.set`。 */
    fun setGlobal(handle: Long, name: String, value: Any?): Int =
        gate.locked { nativeSetGlobal(handle, name, value) }

    /** 注入顶层函数：脚本里直接按名字调，等价于 BeanShell 的 `nameSpace.setMethod`。 */
    fun defineFunction(handle: Long, name: String, receiver: Any, method: String): Int =
        gate.locked { nativeDefineFunction(handle, name, receiver, method) }

    /** 顶层是否有同名函数（脚本函数或宿主注入的）。 */
    fun hasFunction(handle: Long, name: String): Boolean =
        gate.locked { nativeHasFunction(handle, name) }

    /** 串行执行一次按名字的顶层函数回调。 */
    fun callFunction(handle: Long, name: String, args: Array<Any?>?): Any? =
        gate.locked { nativeCallFunction(handle, name, args) }

    /**
     * 完全让出闸门（含重入层数），返回之后恢复需要的次数。
     *
     * 给 `JavaBridge` 的两处「等待别的线程执行脚本」用：
     * `ui(...)` 等主线程跑完动作，以及 `Thread.sleep` 这类阻塞调用等外部事件；
     * 若调用方仍握着闸门，被等的脚本回调就进不来，两边互等到超时。
     */
    fun releaseGate(): Int {
        if (!gate.isHeldByCurrentThread) return 0
        val hold = gate.holdCount
        repeat(hold) { gate.unlock() }
        return hold
    }

    /** 恢复 [releaseGate] 让出的层数。 */
    fun reacquireGate(hold: Int) {
        repeat(hold) { gate.lock() }
    }

    /**
     * 不阻塞地抢闸门：抢到返回 true，调用方用完必须 [exitGate]；抢不到返回 false。
     *
     * 给主线程的脚本回调（点击、`runOnUiThread` 投递的 Runnable）用：
     * 主线程不能为了等闸门而挂起，否则脚本线程在下载图片期间整个界面都会冻住。
     */
    fun tryEnterGate(): Boolean = gate.tryLock()

    /** 释放 [tryEnterGate] 抢到的闸门。 */
    fun exitGate() {
        gate.unlock()
    }

    /** 已经持有闸门时的 lambda 回调（不再重复加锁）。 */
    fun lambdaCallEntered(handle: Long, lambdaId: Long, method: String, args: Array<Any?>?): Any? =
        nativeLambdaCall(handle, lambdaId, method, args)

    private inline fun <T> ReentrantLock.locked(block: () -> T): T {
        lock()
        try {
            return block()
        } finally {
            unlock()
        }
    }

    external fun nativeCreate(host: BshHost): Long

    external fun nativeEval(handle: Long, script: String): Int

    external fun nativeDestroy(handle: Long)

    /** Java 函数式接口代理回调：按注册 id 调用脚本 lambda。 */
    external fun nativeLambdaCall(
        handle: Long,
        lambdaId: Long,
        method: String,
        args: Array<Any?>?
    ): Any?

    /** 脚本对象代理回调：按注册 id 调用脚本实例方法。 */
    external fun nativeScriptCall(
        handle: Long,
        scriptId: Long,
        method: String,
        args: Array<Any?>?
    ): Any?

    external fun nativeSetGlobal(handle: Long, name: String, value: Any?): Int

    external fun nativeDefineFunction(
        handle: Long,
        name: String,
        receiver: Any,
        method: String
    ): Int

    external fun nativeHasFunction(handle: Long, name: String): Boolean

    external fun nativeCallFunction(handle: Long, name: String, args: Array<Any?>?): Any?
}

/** Rust 侧脚本 lambda 在 Java 中的标记对象。 */
internal class LambdaHandle(val session: Long, val id: Long)

/**
 * Rust 侧脚本实例对象在 Java 中的标记对象，回到解释器时还原为原实例。
 *
 * Java 容器（List/Map/Set）会对元素调用 equals/hashCode/toString，
 * 因此这里转交给脚本方法，避免「同一个脚本对象」在 Java 侧退化成引用比较。
 */
internal class ScriptHandle(val session: Long, val id: Long) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        return try {
            NativeBsh.scriptCall(session, id, "equals", arrayOf(other)) as? Boolean ?: false
        } catch (t: Throwable) {
            false
        }
    }

    override fun hashCode(): Int = try {
        NativeBsh.scriptCall(session, id, "hashCode", emptyArray()) as? Int ?: id.hashCode()
    } catch (t: Throwable) {
        id.hashCode()
    }

    override fun toString(): String = try {
        NativeBsh.scriptCall(session, id, "toString", emptyArray()) as? String ?: "ScriptObj"
    } catch (t: Throwable) {
        "ScriptObj"
    }
}
