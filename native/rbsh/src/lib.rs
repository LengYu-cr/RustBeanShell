//! JNI 导出入口。
//!
//! Kotlin 侧契约（`me.lengyu.rbsh.engine.NativeBsh`）：
//! - `nativeCreate(host: BshHost): Long`，失败返回 0
//! - `nativeEval(handle: Long, script: String): Int`，0 成功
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

use jni::objects::{JObject, JObjectArray, JString};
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

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeCreate(
    env: JNIEnv,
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
    match result {
        Ok(Ok(handle)) => handle,
        _ => 0,
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeEval(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
    script: JString,
) -> jint {
    if handle == 0 {
        return RET_BAD_HANDLE;
    }
    let source = match env.get_string(&script) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    let session = unsafe { &mut *(handle as *mut Session) };
    java::set_current_session(handle);

    let outcome = catch_unwind(AssertUnwindSafe(|| session.run(&mut env, &source)));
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
            throw_script_error(&mut env, interp::format_eval_error(msg));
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
        drop(unsafe { Box::from_raw(handle as *mut Session) });
    }));
}

/// 让出会话闸门之前调用：把本线程的调用帧从会话里摘出来。
///
/// 调用方必须仍持有闸门（Kotlin 侧在 unlock 之前调用）；
/// 必须与 `nativeResume` 在同一线程成对出现。
#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeSuspend(
    _env: JNIEnv,
    _this: JObject,
) {
    let handle = java::current_session();
    if handle == 0 {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let session = unsafe { &mut *(handle as *mut Session) };
        let frames = session.suspend_frames();
        SUSPENDED.with(|s| s.borrow_mut().push(frames));
    }));
}

/// 抢回会话闸门之后调用：把挂起时摘走的调用帧接回去。
#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeResume(
    _env: JNIEnv,
    _this: JObject,
) {
    let frames = SUSPENDED.with(|s| s.borrow_mut().pop());
    let handle = java::current_session();
    if let (Some(frames), true) = (frames, handle != 0) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let session = unsafe { &mut *(handle as *mut Session) };
            session.resume_frames(frames);
        }));
    }
}
