//! JNI 导出入口。
//!
//! Kotlin 侧契约（`me.lengyu.rbsh.engine.NativeBsh`）：
//! - `nativeCreate(host: BshHost): Long`，失败返回 0
//! - `nativeEval(handle: Long, script: String): Int`，0 成功
//! - `nativeDestroy(handle: Long)`

mod ast;
mod interp;
mod java;
mod lexer;
mod parser;
mod typecheck;

use std::panic::{catch_unwind, AssertUnwindSafe};

use jni::objects::{JObject, JObjectArray, JString};
use jni::sys::{jint, jlong, jobject};
use jni::JNIEnv;

use interp::Session;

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
            .map_err(|e| format!("无法持有宿主回调: {e}"))?;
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
        Ok(s) => s.to_string_lossy().into_owned(),
        Err(_) => return RET_ERROR,
    };
    let session = unsafe { &mut *(handle as *mut Session) };
    java::set_current_session(handle);

    let outcome = catch_unwind(AssertUnwindSafe(|| session.run(&mut env, &source)));
    match outcome {
        Ok(Ok(())) => RET_OK,
        Ok(Err(msg)) => {
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            RET_ERROR
        }
        Err(_) => {
            java::host_call(&mut env, session.host(), "onError", "解释器内部错误（panic）");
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
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = env.throw_new(
                "java/lang/RuntimeException",
                "lambda 回调内部错误（panic）",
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
            .map(|s| s.to_string_lossy().into_owned())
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
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            let _ = env.throw_new(
                "java/lang/RuntimeException",
                "脚本对象回调内部错误（panic）",
            );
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
        drop(unsafe { Box::from_raw(handle as *mut Session) });
    }));
}
