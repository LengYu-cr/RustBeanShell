package me.lengyu.rbsh.engine

import java.io.Closeable

/** 脚本执行线程栈大小：需支撑解释器最深 500 层递归。 */
private const val EVAL_STACK_SIZE = 16L * 1024 * 1024

/**
 * Kotlin 侧的解释器门面。一个实例对应一个长期存活的会话，
 * 多次 eval 之间保留变量与函数；由调用方在需要干净环境时 close。
 */
class BshEngine private constructor(private var handle: Long) : Closeable {

    /**
     * @return 0 表示成功；非 0 表示脚本执行失败
     *
     * 脚本递归受解释器 MAX_DEPTH 限制（500 层），每层在原生栈上占用较多空间，
     * 协程默认线程栈（约 1MB）不足以支撑，故放到独立的大栈线程执行。
     */
    fun eval(script: String): Int = onWorker(-1) { NativeBsh.eval(handle, script) }

    /** 注入顶层变量：脚本里直接按名字读（对应 BeanShell 的 `interpreter.set`）。 */
    fun setGlobal(name: String, value: Any?): Int =
        NativeBsh.setGlobal(handle, name, value)

    /** 注入顶层函数：脚本里直接按名字调（对应 BeanShell 的 `nameSpace.setMethod`）。 */
    fun defineFunction(name: String, receiver: Any, method: String): Int =
        NativeBsh.defineFunction(handle, name, receiver, method)

    /** 顶层是否有同名函数（脚本函数或宿主注入的）。 */
    fun hasFunction(name: String): Boolean = NativeBsh.hasFunction(handle, name)

    /** 按名字调用顶层函数，返回值原样交回；脚本递归同样需要大栈线程。 */
    fun callFunction(name: String, vararg args: Any?): Any? =
        onWorker(null) { NativeBsh.callFunction(handle, name, arrayOf(*args)) }

    /** 在 16MB 栈的独立线程执行，并把线程里的异常与返回值带回调用方。 */
    private fun <T> onWorker(default: T, block: () -> T): T {
        var value = default
        var failure: Throwable? = null
        val worker = Thread(null, {
            try {
                value = block()
            } catch (t: Throwable) {
                failure = t
            }
        }, "rbsh-eval", EVAL_STACK_SIZE)
        worker.start()
        worker.join()
        failure?.let { throw it }
        return value
    }

    override fun close() {
        if (handle != 0L) {
            NativeBsh.nativeDestroy(handle)
            handle = 0L
        }
    }

    companion object {
        fun isAvailable(): Boolean = NativeBsh.isLoaded

        fun loadError(): String? = NativeBsh.loadError

        fun create(host: BshHost): BshEngine? {
            if (!NativeBsh.isLoaded) return null
            val handle = NativeBsh.nativeCreate(host)
            return if (handle == 0L) null else BshEngine(handle)
        }
    }
}
