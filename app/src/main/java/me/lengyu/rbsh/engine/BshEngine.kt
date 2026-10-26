package me.lengyu.rbsh.engine

import java.io.Closeable

/**
 * Kotlin 侧的解释器门面。一个实例对应一个长期存活的会话，
 * 多次 eval 之间保留变量与函数；由调用方在需要干净环境时 close。
 */
class BshEngine private constructor(private var handle: Long) : Closeable {

    /** @return 0 表示成功；非 0 表示脚本执行失败 */
    fun eval(script: String): Int = NativeBsh.nativeEval(handle, script)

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
