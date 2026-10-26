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
    fun eval(script: String): Int {
        var code = -1
        var failure: Throwable? = null
        val worker = Thread(null, {
            try {
                code = NativeBsh.nativeEval(handle, script)
            } catch (t: Throwable) {
                failure = t
            }
        }, "rbsh-eval", EVAL_STACK_SIZE)
        worker.start()
        worker.join()
        failure?.let { throw it }
        return code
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
