//! JNI 导出入口。
//!
//! Kotlin 侧契约（`me.lengyu.rbsh.engine.NativeBsh`）：
//! - `nativeCreate(host: BshHost, key: Long): Long`，失败返回 0
//!   `key` 是 Kotlin 侧生成的单调递增会话 id，不随会话地址复用而复用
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
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, OnceLock};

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

/// 尚未被 `nativeDestroy` 摘牌的会话句柄。
///
/// 所有原生入口都在宿主闸门内执行，摘牌（`nativeDestroy` 开头）与入口的登记因此是串行的：
/// 摘牌之后进来的旧句柄一律被拒绝，不会再解引用 `Session`。
fn live_sessions() -> &'static Mutex<HashSet<i64>> {
    static LIVE: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn session_alive(handle: i64) -> bool {
    live_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&handle)
}

/// JNI 入口的会话守卫。
///
/// 进入时校验句柄仍活跃、登记「进行中的入口」、把当前线程的会话切到该句柄；
/// 退出时把当前线程的会话恢复成进入前的值，并在会话已销毁且自己是最后一个入口时
/// 释放会话内存。
///
/// 有了它，`nativeDestroy` 遇到仍在执行的线程时只需标记销毁、推迟释放：
/// 被唤醒的线程回到原生侧时会话依然有效，脚本在下一条语句 / 调用处停止。
struct SessionGuard {
    handle: i64,
    /// 进入前的 Java 侧会话键（见 [`interp::Session::key`]）。
    prev: i64,
    /// 进入前的原生句柄（裸地址），`nativeSuspend` / `nativeResume` 用它定位会话。
    prev_raw: i64,
    /// 本入口的 JNIEnv 原始指针：释放会话时归还句柄槽位要用。
    env: *mut jni::sys::JNIEnv,
    /// 把本线程标成「正在原生代码里」，析构归还句柄槽位时才能拿到 env。
    _native: java::EnvGuard,
    /// 让回调入口里创建的 lambda 也能登记进会话的 lambda 表。
    /// 以前只有 `nativeEval` 设置它，回调 / `callFunction` 里创建的闭包从未入表，
    /// Java 再回调时直接报 `lambda is no longer valid`。
    session_ptr: interp::SessionPtrGuard,
}

impl SessionGuard {
    /// 句柄已销毁（或从未存在）时返回 `None`，调用方不得再触碰该句柄。
    fn enter(handle: i64, env: &mut JNIEnv) -> Option<SessionGuard> {
        if !session_alive(handle) {
            return None;
        }
        let session = unsafe { &mut *(handle as *mut Session) };
        session.entry_entered();
        let prev = java::current_session();
        let prev_raw = java::current_raw();
        java::set_current_session(session.key());
        java::set_current_raw(handle);
        let ptr = env.get_raw();
        let session_ptr = interp::set_current_session(session);
        Some(SessionGuard {
            handle,
            prev,
            prev_raw,
            env: ptr,
            _native: java::enter_native(env),
            session_ptr,
        })
    }

    fn session(&mut self) -> &mut Session {
        unsafe { &mut *(self.handle as *mut Session) }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        java::set_current_session(self.prev);
        java::set_current_raw(self.prev_raw);
        if self.session().entry_left() {
            // 会话马上要整棵释放，先摘掉线程登记：释放 lambda 代理触发的钩子只会空操作。
            interp::clear_current_session_ptr();
            self.session_ptr.disarm();
            // SAFETY: 仍在本次 JNI 调用内，`env` 有效。
            if let Ok(mut env) = unsafe { JNIEnv::from_raw(self.env) } {
                free_session(&mut env, self.handle);
            }
        }
    }
}

/// 释放会话内存，随后清掉它在 Kotlin 侧的句柄表。
///
/// 会话里的对象引用随 `Session` 一起释放，归还槽位要用到 env；表在整个会话
/// 存活期间（包括被推迟释放的那段时间）都必须留着。表按会话键（不是地址）清，
/// 之后残留的旧引用再归还也查不到表，不会落到复用了同一地址的新会话上。
fn free_session(env: &mut JNIEnv, handle: i64) {
    let session = unsafe { &mut *(handle as *mut Session) };
    let key = session.key();
    drop(unsafe { Box::from_raw(handle as *mut Session) });
    java::handle_destroy(env, key);
}

/// 销毁会话时没有线程还在执行该会话的脚本，也没有挂起帧：立即释放。
/// 否则只标记，内存由最后一个退出的 [`SessionGuard`] 释放。
///
/// 两种情况都必须在摘牌之后调用（见 [`live_sessions`]）。
unsafe fn destroy_session(env: &mut JNIEnv, handle: i64) {
    let session = unsafe { &mut *(handle as *mut Session) };
    session.mark_destroyed();
    if !session.has_active_entries() {
        interp::clear_current_session_ptr();
        free_session(env, handle);
    }
}

/// 回调因会话已销毁而中断：这是关闭会话的正常结果，不是脚本错误。
/// 不回报宿主、不向 Java 抛异常——脚本线程（如 `new Thread(r).start()` 的 run）
/// 里没有任何处理者，抛出去会作为未捕获异常直接杀掉进程。
/// 返回 `true` 表示已按「静默结束」处理，调用方只应返回空值。
fn swallow_if_closed(env: &mut JNIEnv, handle: i64) -> bool {
    let session = unsafe { &*(handle as *mut Session) };
    if !session.is_closed() {
        return false;
    }
    java::clear_pending(env);
    true
}

/// 把脚本错误抛给宿主。消息里的 `at 帧` 行经 `JavaBridge.scriptException`
/// 转成真实的 `StackTraceElement`，让 Java / logcat 的栈顶是脚本函数。
fn throw_script_error(env: &mut JNIEnv, msg: String) {
    if let Ok(interp::Value::Obj(g)) = java::call_static(
        env,
        "me.lengyu.rbsh.engine.JavaBridge",
        "scriptException",
        &[interp::Value::Str(msg.clone().into())],
    ) {
        let th = jni::objects::JThrowable::from(g.load(env));
        if env.throw(th).is_ok() {
            return;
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
    key: jlong,
) -> jlong {
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<jlong, String> {
        let global = env
            .new_global_ref(&host)
            .map_err(|e| format!("failed to retain the host callback: {e}"))?;
        let mut session = Box::new(Session::new(global, key));
        // 自检钩子只在宿主是 debug 包的 ScriptProbe（其匿名宿主对象类名以它开头）时启用。
        // release 包里没有这个类，开关保持关闭。
        if let Ok(host_class) = env.get_object_class(&host) {
            session.probe_hooks = env
                .call_method(&host_class, "getName", "()Ljava/lang/String;", &[])
                .ok()
                .and_then(|v| v.l().ok())
                .and_then(|o| {
                    let js = JString::from(o);
                    env.get_string(&js).ok().map(|s| String::from(s))
                })
                .map(|n| n.starts_with("me.lengyu.rbsh.ScriptProbe"))
                .unwrap_or(false);
        }
        let handle = Box::into_raw(session) as jlong;
        live_sessions()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle);
        Ok(handle)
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
    let Some(mut guard) = SessionGuard::enter(handle, &mut env) else {
        return RET_BAD_HANDLE;
    };
    let session = guard.session();

    let outcome = catch_unwind(AssertUnwindSafe(|| session.run_file(&mut env, &source, path, root)));
    // Java 回收掉的逃逸代理，闭包和它保住的帧在这里收尾。
    let _ = catch_unwind(AssertUnwindSafe(|| session.collect_weak_lambdas(&mut env)));
    // 实例都已销毁的匿名接口类定义一并回收。
    session.prune_anon_classes();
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
        Err(payload) => {
            session.reset_after_panic(&mut env);
            let msg = format!("interpreter panicked: {}", panic_message(payload));
            let _ = catch_unwind(AssertUnwindSafe(|| log_error(&mut env, &msg)));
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
    let Some(mut guard) = SessionGuard::enter(handle, &mut env) else {
        return std::ptr::null_mut();
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let vals = read_args(&mut env, &args)?;
        let session = guard.session();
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
            if swallow_if_closed(&mut env, handle) {
                return std::ptr::null_mut();
            }
            // 回调异常同时回报宿主，否则只能在点击分发线程里静默丢失。
            let msg = interp::format_eval_error(msg);
            let session = unsafe { &*(handle as *mut Session) };
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            guard.session().reset_after_panic(&mut env);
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
    let Some(mut guard) = SessionGuard::enter(handle, &mut env) else {
        return std::ptr::null_mut();
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let name = env
            .get_string(&method)
            .map(String::from)
            .map_err(|e| e.to_string())?;
        let vals = read_args(&mut env, &args)?;
        let session = guard.session();
        let result = session.call_script_obj_by_id(&mut env, script_id, &name, &vals)?;
        let obj = java::to_java(&mut env, &result)?;
        let local = env.new_local_ref(&obj).map_err(|e| e.to_string())?;
        Ok(local.into_raw())
    }));
    match outcome {
        Ok(Ok(raw)) => raw,
        Ok(Err(msg)) => {
            if swallow_if_closed(&mut env, handle) {
                return std::ptr::null_mut();
            }
            let msg = interp::format_eval_error(msg);
            let session = unsafe { &*(handle as *mut Session) };
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            guard.session().reset_after_panic(&mut env);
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
    let Some(mut guard) = SessionGuard::enter(handle, &mut env) else {
        return std::ptr::null_mut();
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let name = env
            .get_string(&method)
            .map(String::from)
            .map_err(|e| e.to_string())?;
        // token 注册项里的会话必须与当前会话一致：句柄被复用时旧实例的残留回调
        // 不能串到新会话的闭包上。注册时记的是公开会话号（current_session），
        // 不是这里的原始句柄，所以要用同一个号来查。
        let lambda_id = java::subclass_method(token, java::current_session(), &name).ok_or_else(|| {
            format!("the anonymous class instance is no longer attached (method {name})")
        })?;
        let vals = read_args(&mut env, &args)?;
        let session = guard.session();
        // 闭包的 `this_obj` 已指向脚本实例（带 java_handle），这里不用 `_self`。
        let result = session.call_lambda_by_id(&mut env, lambda_id, &vals)?;
        let obj = java::to_java(&mut env, &result)?;
        let local = env.new_local_ref(&obj).map_err(|e| e.to_string())?;
        Ok(local.into_raw())
    }));
    match outcome {
        Ok(Ok(raw)) => raw,
        Ok(Err(msg)) => {
            if swallow_if_closed(&mut env, handle) {
                return std::ptr::null_mut();
            }
            let msg = interp::format_eval_error(msg);
            let session = unsafe { &*(handle as *mut Session) };
            java::host_call(&mut env, session.host(), "onError", &msg);
            java::clear_pending(&mut env);
            throw_script_error(&mut env, msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            guard.session().reset_after_panic(&mut env);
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
    let Some(mut guard) = SessionGuard::enter(handle, &mut env) else {
        return RET_BAD_HANDLE;
    };
    let name = match env.get_string(&name) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        let v = java::from_java(&mut env, value)?;
        let session = guard.session();
        session.set_global(&name, v);
        Ok(())
    }));
    match outcome {
        Ok(Ok(())) => RET_OK,
        Ok(Err(msg)) => {
            report_entry_error(&mut env, handle, &format!("setGlobal(\"{name}\") failed: {msg}"));
            RET_ERROR
        }
        Err(_) => {
            report_entry_error(&mut env, handle, "internal interpreter error (panic) in setGlobal");
            RET_PANIC
        }
    }
}

/// `setGlobal` / `defineFunction` 没有自己的返回值通道：失败原因既要回报宿主
/// （`onError`），也要写 logcat，不能只剩一个非 0 返回码。
fn report_entry_error(env: &mut JNIEnv, handle: jlong, msg: &str) {
    // 守卫仍在调用方的作用域里活着，会话内存这里可以安全借用。
    let session = unsafe { &*(handle as *mut Session) };
    java::host_call(env, session.host(), "onError", msg);
    java::clear_pending(env);
    log_error(env, msg);
}

/// 把 Java 侧传来的 `Object[]` 实参逐个转成脚本值；`args` 为 null 时得到空数组。
fn read_args(env: &mut JNIEnv, args: &JObjectArray) -> Result<Vec<interp::Value>, String> {
    let mut vals: Vec<interp::Value> = Vec::new();
    if args.is_null() {
        return Ok(vals);
    }
    let len = env.get_array_length(args).map_err(|e| e.to_string())?;
    vals.reserve(len as usize);
    for i in 0..len {
        let el = env
            .get_object_array_element(args, i)
            .map_err(|e| e.to_string())?;
        vals.push(java::from_java(env, el)?);
    }
    Ok(vals)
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
    let Some(mut guard) = SessionGuard::enter(handle, &mut env) else {
        return RET_BAD_HANDLE;
    };
    let name = match env.get_string(&name) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    let method = match env.get_string(&method) {
        Ok(s) => String::from(s),
        Err(_) => return RET_ERROR,
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        // `from_java` 会持有 receiver 的全局引用，随会话一起存活到 nativeDestroy
        let v = java::from_java(&mut env, receiver)?;
        let session = guard.session();
        session.define_host_func(name.clone(), v, method);
        Ok(())
    }));
    match outcome {
        Ok(Ok(())) => RET_OK,
        Ok(Err(msg)) => {
            report_entry_error(
                &mut env,
                handle,
                &format!("defineFunction(\"{name}\") failed: {msg}"),
            );
            RET_ERROR
        }
        Err(_) => {
            report_entry_error(
                &mut env,
                handle,
                "internal interpreter error (panic) in defineFunction",
            );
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
    let Some(mut _guard) = SessionGuard::enter(handle, &mut env) else {
        return JNI_FALSE;
    };
    let name = match env.get_string(&name) {
        Ok(s) => String::from(s),
        Err(_) => return JNI_FALSE,
    };
    let session = _guard.session();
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
    let Some(mut guard) = SessionGuard::enter(handle, &mut env) else {
        return std::ptr::null_mut();
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jobject, String> {
        let name = env
            .get_string(&name)
            .map(String::from)
            .map_err(|e| e.to_string())?;
        let vals = read_args(&mut env, &args)?;
        let session = guard.session();
        let result = session.call_function(&mut env, &name, &vals)?;
        let obj = java::to_java(&mut env, &result)?;
        let local = env.new_local_ref(&obj).map_err(|e| e.to_string())?;
        Ok(local.into_raw())
    }));
    match outcome {
        Ok(Ok(raw)) => raw,
        Ok(Err(msg)) => {
            if swallow_if_closed(&mut env, handle) {
                return std::ptr::null_mut();
            }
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
            guard.session().reset_after_panic(&mut env);
            let _ = env.throw_new("java/lang/RuntimeException", "internal error in function call (panic)");
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_me_lengyu_rbsh_engine_NativeBsh_nativeDestroy(
    mut env: JNIEnv,
    _this: JObject,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    // 先摘牌：之后的任何入口都会被 SessionGuard 拒绝，不会踩到正在释放的会话。
    live_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&handle);
    // 释放注册表和会话都会归还句柄槽位，需要 env。
    let _native = java::enter_native(&mut env);
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // 先摘掉该会话的脚本实例 / 方法引用注册表
        java::clear_session_registries(handle);
        // 销毁后不会再 resume：本线程还挂着的、属于该会话的帧必须丢掉，
        // 否则帧里的 Rc（脚本对象、数组）会一直活到线程退出。
        // 其他线程上的帧由其线程在 nativeResume 里自行丢弃。
        SUSPENDED.with(|s| s.borrow_mut().retain(|f| f.session != handle));
        unsafe { destroy_session(&mut env, handle) };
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
    let handle = java::current_raw();
    if handle == 0 {
        // 没有会话可挂起，也无需 nativeResume 配合
        return JNI_TRUE;
    }
    // 会话已销毁时内存仍然有效：能走到这里说明本线程正处在该会话的某个入口守卫里
    // （nativeEval / 回调入口），守卫退出之前会话内存不会被释放。此时照常摘帧、
    // 直接丢弃并放行闸门；若因为句柄已摘牌就拒绝放行，这个线程会带着整副调用帧
    // 回到脚本里继续循环，闸门被它永久持有，其他线程和主线程回调全部阻塞。
    // 脚本随后会在下一条语句 / 下一轮循环处以 "interpreter session closed" 停止。
    let alive = session_alive(handle);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let session = unsafe { &mut *(handle as *mut Session) };
        let frames = session.suspend_frames(handle);
        if alive {
            SUSPENDED.with(|s| s.borrow_mut().push(frames));
        }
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
    mut env: JNIEnv,
    _this: JObject,
) {
    let handle = java::current_raw();
    if handle == 0 {
        return;
    }
    if !session_alive(handle) {
        // 挂起期间宿主销毁了会话：丢掉本线程残留的帧。会话内存由仍在进行的
        // 入口守卫保活到脚本返回，脚本在下一条语句处以 "session closed" 停止。
        SUSPENDED.with(|s| s.borrow_mut().retain(|f| f.session != handle));
        return;
    }
    // 只接回属于当前会话、且由当前线程挂起的帧：多个线程可以同时挂起在同一个
    // 会话上（一个在 sleep、一个在等监视器），只按会话取会让先醒的线程接走别人的帧。
    // 销毁后残留的旧帧也不能塞进另一个会话（句柄不同，帧里的局部变量/this 对不上号）。
    let tid = std::thread::current().id();
    let frames = SUSPENDED.with(|s| {
        let mut stack = s.borrow_mut();
        stack
            .iter()
            .rposition(|f| f.session == handle && f.thread == tid)
            .map(|i| stack.remove(i))
    });
    let Some(frames) = frames else {
        // 没有配对的挂起帧却走到恢复：不静默吞掉，否则调用栈少了几帧却无任何线索
        let msg = format!("interpreter resume: no suspended frames for session {handle}");
        let _ = catch_unwind(AssertUnwindSafe(|| log_error(&mut env, &msg)));
        return;
    };
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let session = unsafe { &mut *(handle as *mut Session) };
        session.resume_frames(frames);
    }));
}
