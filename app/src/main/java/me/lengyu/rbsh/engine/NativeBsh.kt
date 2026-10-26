package me.lengyu.rbsh.engine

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
}

/** Rust 侧脚本 lambda 在 Java 中的标记对象。 */
internal class LambdaHandle(val session: Long, val id: Long)

/** Rust 侧脚本实例对象在 Java 中的标记对象，回到解释器时还原为原实例。 */
internal class ScriptHandle(val id: Long)
