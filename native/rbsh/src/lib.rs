//! JNI 导出入口。
//!
//! Kotlin 侧契约（`me.lengyu.rbsh.engine.NativeBsh`）：
//! - `nativeCreate(host: BshHost): Long`，失败返回 0
//! - `nativeEval(handle: Long, script: String, path: String?, root: String?): Int`，0 成功
//!   `path` 是当前脚本文件路径，`root` 是脚本根目录；声明了 `package a.b;`
//!   的脚本按 `<root>/a/b/Xxx.java` 布局解析与按需加载同包类型。
//! - `nativeSetGlobal(handle, name, value): Int`，注入顶层变量
//! - `nativeDefineFunction(handle, name, receiver, method): Int`，注入顶层函数
//! - `nativeHasFunction(handle, name): Boolean`
//! - `nativeCallFunction(handle, name, args): Any?`，按名字调用顶层函数
//! - `nativeDestroy(handle: Long)`

mod ast;
mod interp;
mod java;
mod lexer;
mod parser;
mod typecheck;

use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};

use jni::objects::{JObject, JObjectArray, JString, JValue};
use jni::sys::{jboolean, jint, jlong, jobject, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

use interp::Session;

thread_local! {
    /// 当前线程让出闸门时摘下来的解释器状态（同一线程可多层挂起，按栈配对）。
    static SUSPENDED: RefCell<Vec<Box<interp::ThreadFrames>>> = const { RefCell::new(Vec::new()) };
}

const RET_OK: jint = 0;
const RET_BAD_HANDLE: jint = 1;
const RET_ERROR: jint = 2;
const RET_PANIC: jint = 3;

/// 把脚本错误抛给宿主。消息里的 `at 帧` 行经 `JavaBridge.scriptException`
/// 转成真实的 `StackTraceElement`，让 Java / logcat 的栈顶是脚本函数。
fn throw_script_error(env: &mut JNIEnv, msg: String) {
    if let Ok(interp::Value::Obj(g)) = java::call_static(
        env,
        "me.lengyu.rbsh.engine.JavaBridge",
        "scriptException",
        &[interp::Value::Str(msg.clone())],
    ) {
        if let Ok(local) = env.new_local_ref(&g) {
            let th = jni::objects::JThrowable::from(local);
            if env.throw(th).is_ok() {
                return;
            }
        }
    }
    let _ = env.throw_new("java/lang/RuntimeException", msg);
}

/// 读取可空的 JNI 字符串：null 或空串都视为「未提供」。
fn read_opt_string(env: &mut JNIEnv, s: &JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    match env.get_string(s) {
        Ok(v) => {
            let v = String::from(v);
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
        Err(_) => None,
    }
}

/// 取出 `catch_unwind` 载荷里的 panic 文本（`panic!("..")` 与 `panic!("{}", x)` 两种）。
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// `nativeCreate` 失败时的唯一报告通道：此时没有会话可挂 host 回调，
/// 只能拿传进来的 host 直接调 `onError`，再补一条 logcat。
fn report_create_failure(env: &mut JNIEnv, host: &JObject, msg: &str) {
    if let Ok(g) = env.new_global_ref(host) {
        java::host_call(env, &g, "onError", msg);
        java::clear_pending(env);
    }
    log_error(env, msg);
}

/// 写一条 `Log.e("rbsh", msg)`；失败静默，但会清掉挂起异常。
pub(crate) fn log_error(env: &mut JNIEnv, msg: &str) {
    // 诊断日志不该被上一步遗留的挂起异常吞掉：JNI 调用在有挂起异常时会直接失败。
    java::clear_pending(env);
    if let (Ok(log), Ok(tag), Ok(text)) = (
        env.find_class("android/util/Log"),
        env.new_string("rbsh"),
        env.new_string(msg),
    ) {
        let tag: JObject = tag.into();
        let text: JObject = text.into();
        let _ = env.call_static_method(
            log,
            "e",
            "(Ljava/lang/String;Ljava/lang/String;)I",
            &[JValue::Object(&tag), JValue::Object(&text)],
        );
    }
    java::clear_pending(env);
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeCreate(
    mut env: JNIEnv,
    _this: JObject,
    host: JObject,
) -> jlong {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<jlong, String> {
        let global = env
            .new_global_ref(&host)
            .map_err(|e| format!("failed to retain the host callback: {e}"))?;
        let session = Box::new(Session::new(global));
        Ok(Box::into_raw(session) as jlong)
    }));
    // 报告路径本身也不能把 panic 抛出 FFI 边界：上面的 catch_unwind 已经用掉，
    // 宿主回调 / Log 调用一旦 panic 就会直接 abort。
    let report = |env: &mut JNIEnv, msg: &str| {
        let _ = catch_unwind(AssertUnwindSafe(|| report_create_failure(env, &host, msg)));
    };
    match result {
        Ok(Ok(handle)) => handle,
        Ok(Err(msg)) => {
            // 会话没建起来，Kotlin 侧只会拿到 0 / null，原因必须在这里报出去。
            report(
                &mut env,
                &format!("failed to create the interpreter session: {msg}"),
            );
            0
        }
        Err(payload) => {
            report(
                &mut env,
                &format!(
                    "interpreter session creation panicked: {}",
                    panic_message(payload)
                ),
            );
            0
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeEval(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    script: JString,
    path: JString,
    root: JString,
) -> jint {
    if handle == 0 {
        return RET_BAD_HANDLE;
    }
    let source = match env.get_string(&script) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    let path = read_opt_string(&mut env, &path).map(std::path::PathBuf::from);
    let root = read_opt_string(&mut env, &root).map(std::path::PathBuf::from);
    let session = unsafe { &mut *(handle as *mut Session) };
    java::set_current_session(handle);

    let outcome = catch_unwind(AssertUnwindSafe(|| session.run_file(&mut env, &source, path, root)));
    match outcome {
        Ok(Ok(())) => {
            // 把最后一条表达式语句的值回传给宿主（对应 BshHost.onResult）。
            if !matches!(session.last_value(), interp::Value::Null) {
                let text = java::to_string_value(&mut env, session.last_value());
                java::host_call(&mut env, session.host(), "onResult", &text);
                java::clear_pending(&mut env);
            }
            RET_OK
        }
        Ok(Err(msg)) => {
            let msg = interp::format_eval_error(msg);
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            RET_ERROR
        }
        Err(_) => {
            java::host_call(&mut env, session.host(), "onError", "internal interpreter error (panic)");
            java::clear_pending(&mut env);
            RET_PANIC
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeLambdaCall(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    lambda_id: jlong,
    _method: JString,
    args: JObjectArray,
) -> jobject {
    if handle == 0 {
        return std::ptr::null_mut();
    }
    java::set_current_session(handle);
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let mut vals: Vec<interp::Value> = Vec::new();
        if !args.is_null() {
            let len = env.get_array_length(&args).map_err(|e| e.to_string())?;
            vals.reserve(len as usize);
            for i in 0..len {
                let el = env
                    .get_object_array_element(&args, i)
                    .map_err(|e| e.to_string())?;
                vals.push(java::from_java(&mut env, el)?);
            }
        }
        let session = unsafe { &mut *(handle as *mut Session) };
        // 负 id 表示方法引用，非负 id 表示脚本 lambda
        let result = if lambda_id < 0 {
            session.call_method_ref_by_id(&mut env, lambda_id, &vals)?
        } else {
            session.call_lambda_by_id(&mut env, lambda_id as usize, &vals)?
        };
        let obj = java::to_java(&mut env, &result)?;
        // 跨 JNI 返回给 Java 的必须是局部引用；脚本对象持有的是全局引用，
        // 直接返回在 ART 上会被当成空值，这里统一转成本次调用的局部引用。
        let local = env.new_local_ref(&obj).map_err(|e| e.to_string())?;
        Ok(local.into_raw())
    }));
    match outcome {
        Ok(Ok(raw)) => raw,
        Ok(Err(msg)) => {
            // 回调异常同时回报宿主，否则只能在点击分发线程里静默丢失。
            let msg = interp::format_eval_error(msg);
            let session = unsafe { &*(handle as *mut Session) };
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = env.throw_new(
                "java/lang/RuntimeException",
                "internal error in lambda callback (panic)",
            );
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeScriptCall(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    script_id: jlong,
    method: JString,
    args: JObjectArray,
) -> jobject {
    if handle == 0 {
        return std::ptr::null_mut();
    }
    java::set_current_session(handle);
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let name = env
            .get_string(&method)
            .map(String::from)
            .map_err(|e| e.to_string())?;
        let mut vals: Vec<interp::Value> = Vec::new();
        if !args.is_null() {
            let len = env.get_array_length(&args).map_err(|e| e.to_string())?;
            vals.reserve(len as usize);
            for i in 0..len {
                let el = env
                    .get_object_array_element(&args, i)
                    .map_err(|e| e.to_string())?;
                vals.push(java::from_java(&mut env, el)?);
            }
        }
        let session = unsafe { &mut *(handle as *mut Session) };
        let result = session.call_script_obj_by_id(&mut env, script_id, &name, &vals)?;
        let obj = java::to_java(&mut env, &result)?;
        let local = env.new_local_ref(&obj).map_err(|e| e.to_string())?;
        Ok(local.into_raw())
    }));
    match outcome {
        Ok(Ok(raw)) => raw,
        Ok(Err(msg)) => {
            let msg = interp::format_eval_error(msg);
            let session = unsafe { &*(handle as *mut Session) };
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = env.throw_new(
                "java/lang/RuntimeException",
                "internal error in script object callback (panic)",
            );
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeSubclassCall(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    token: jlong,
    method: JString,
    _self: JObject,
    args: JObjectArray,
) -> jobject {
    if handle == 0 || token == 0 {
        return std::ptr::null_mut();
    }
    java::set_current_session(handle);
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let name = env
            .get_string(&method)
            .map(String::from)
            .map_err(|e| e.to_string())?;
        // token 注册项里的会话必须与传入句柄一致：句柄被复用时旧实例的残留回调
        // 不能串到新会话的闭包上。
        let lambda_id = java::subclass_method(token, handle, &name).ok_or_else(|| {
            format!("the anonymous class instance is no longer attached (method {name})")
        })?;
        let mut vals: Vec<interp::Value> = Vec::new();
        if !args.is_null() {
            let len = env.get_array_length(&args).map_err(|e| e.to_string())?;
            vals.reserve(len as usize);
            for i in 0..len {
                let el = env
                    .get_object_array_element(&args, i)
                    .map_err(|e| e.to_string())?;
                vals.push(java::from_java(&mut env, el)?);
            }
        }
        let session = unsafe { &mut *(handle as *mut Session) };
        // 闭包的 `this_obj` 已指向脚本实例（带 java_handle），这里不用 `_self`。
        let result = session.call_lambda_by_id(&mut env, lambda_id, &vals)?;
        let obj = java::to_java(&mut env, &result)?;
        let local = env.new_local_ref(&obj).map_err(|e| e.to_string())?;
        Ok(local.into_raw())
    }));
    match outcome {
        Ok(Ok(raw)) => raw,
        Ok(Err(msg)) => {
            let msg = interp::format_eval_error(msg);
            let session = unsafe { &*(handle as *mut Session) };
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = env.throw_new(
                "java/lang/RuntimeException",
                "internal error in subclass callback (panic)",
            );
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeSetGlobal(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    name: JString,
    value: JObject,
) -> jint {
    if handle == 0 {
        return RET_BAD_HANDLE;
    }
    let name = match env.get_string(&name) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    java::set_current_session(handle);
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        let v = java::from_java(&mut env, value)?;
        let session = unsafe { &mut *(handle as *mut Session) };
        session.set_global(&name, v);
        Ok(())
    }));
    match outcome {
        Ok(Ok(())) => RET_OK,
        Ok(Err(_)) => {
            java::clear_pending(&mut env);
            RET_ERROR
        }
        Err(_) => {
            java::clear_pending(&mut env);
            RET_PANIC
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeDefineFunction(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    name: JString,
    receiver: JObject,
    method: JString,
) -> jint {
    if handle == 0 {
        return RET_BAD_HANDLE;
    }
    let name = match env.get_string(&name) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    let method = match env.get_string(&method) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    java::set_current_session(handle);
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        // `from_java` 会持有 receiver 的全局引用，随会话一起存活到 nativeDestroy
        let v = java::from_java(&mut env, receiver)?;
        let session = unsafe { &mut *(handle as *mut Session) };
        session.define_host_func(name, v, method);
        Ok(())
    }));
    match outcome {
        Ok(Ok(())) => RET_OK,
        Ok(Err(_)) => {
            java::clear_pending(&mut env);
            RET_ERROR
        }
        Err(_) => {
            java::clear_pending(&mut env);
            RET_PANIC
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeHasFunction(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    name: JString,
) -> jboolean {
    if handle == 0 {
        return JNI_FALSE;
    }
    let name = match env.get_string(&name) {
        Ok(s) => String::from(s),
        Err(_) => return JNI_FALSE,
    };
    let session = unsafe { &mut *(handle as *mut Session) };
    if session.has_function(&name) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeCallFunction(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    name: JString,
    args: JObjectArray,
) -> jobject {
    if handle == 0 {
        return std::ptr::null_mut();
    }
    java::set_current_session(handle);
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let name = env
            .get_string(&name)
            .map(String::from)
            .map_err(|e| e.to_string())?;
        let mut vals: Vec<interp::Value> = Vec::new();
        if !args.is_null() {
            let len = env.get_array_length(&args).map_err(|e| e.to_string())?;
            vals.reserve(len as usize);
            for i in 0..len {
                let el = env
                    .get_object_array_element(&args, i)
                    .map_err(|e| e.to_string())?;
                vals.push(java::from_java(&mut env, el)?);
            }
        }
        let session = unsafe { &mut *(handle as *mut Session) };
        let result = session.call_function(&mut env, &name, &vals)?;
        let obj = java::to_java(&mut env, &result)?;
        let local = env.new_local_ref(&obj).map_err(|e| e.to_string())?;
        Ok(local.into_raw())
    }));
    match outcome {
        Ok(Ok(raw)) => raw,
        Ok(Err(msg)) => {
            // 与 nativeLambdaCall 一致：回调异常同时回报宿主，
            // 否则按名字调用的错误只在抛出点可见，宿主日志里什么都没有。
            let msg = interp::format_eval_error(msg);
            let session = unsafe { &*(handle as *mut Session) };
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = env.throw_new("java/lang/RuntimeException", "internal error in function call (panic)");
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeDestroy(
    _env: JNIEnv,
    _this: JObject,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // 先摘掉该会话的脚本实例 / 方法引用注册表，再释放会话本身
        java::clear_session_registries(handle);
        // 销毁后不会再 resume：本线程还挂着的、属于该会话的帧必须丢掉，
        // 否则帧里的 Rc（脚本对象、数组）会一直活到线程退出。
        // 挂起栈是线程局部的，别的线程上的帧随其线程结束自然释放。
        SUSPENDED.with(|s| s.borrow_mut().retain(|f| f.session != handle));
        drop(unsafe { Box::from_raw(handle as *mut Session) });
    }));
}

/// 让出会话闸门之前调用：把本线程的调用帧从会话里摘出来。
///
/// 调用方必须仍持有闸门（Kotlin 侧在 unlock 之前调用）；
/// 必须与 `nativeResume` 在同一线程成对出现。
///
/// 返回 `false` 表示摘帧过程中 panic：此时帧可能只摘了一半，调用方**不能**解锁闸门，
/// 否则别的线程进来后帧交错，恢复时会报未定义变量（缺陷 #1 的原症状）。
#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeSuspend(
    mut env: JNIEnv,
    _this: JObject,
) -> jboolean {
    let handle = java::current_session();
    if handle == 0 {
        // 没有会话可挂起，也无需 nativeResume 配合
        return JNI_TRUE;
    }
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let session = unsafe { &mut *(handle as *mut Session) };
        let frames = session.suspend_frames(handle);
        SUSPENDED.with(|s| s.borrow_mut().push(frames));
    }));
    match outcome {
        Ok(()) => JNI_TRUE,
        Err(payload) => {
            // 报告路径本身也不能再把 panic 抛出 FFI 边界
            let msg = format!(
                "interpreter suspend panicked: {}; gate stays locked",
                panic_message(payload)
            );
            let _ = catch_unwind(AssertUnwindSafe(|| log_error(&mut env, &msg)));
            JNI_FALSE
        }
    }
}

/// 抢回会话闸门之后调用：把挂起时摘走的调用帧接回去。
#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeResume(
    _env: JNIEnv,
    _this: JObject,
) {
    let handle = java::current_session();
    if handle == 0 {
        return;
    }
    // 只接回属于当前会话的帧：销毁后残留的旧帧不能塞进另一个会话
    // （句柄不同，帧里的局部变量/this 对不上号）。
    let frames = SUSPENDED.with(|s| {
        let mut stack = s.borrow_mut();
        stack
            .iter()
            .rposition(|f| f.session == handle)
            .map(|i| stack.remove(i))
    });
    let Some(frames) = frames else {
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let session = unsafe { &mut *(handle as *mut Session) };
        session.resume_frames(frames);
    }));
}
