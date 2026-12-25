//! Java 互操作。
//!
//! 复杂的反射逻辑（重载匹配、类解析、装箱拆箱）放在 Kotlin 侧的
//! `me.lengyu.rbsh.engine.JavaBridge` 中，Rust 只做固定的静态调用，
//! 避免在这里解析 Java 方法签名。

use jni::objects::{
    GlobalRef, JBooleanArray, JByteArray, JCharArray, JClass, JDoubleArray, JFloatArray, JIntArray,
    JLongArray, JMethodID, JObject, JObjectArray, JShortArray, JStaticMethodID, JString,
    JValue,
    JValueOwned, JFieldID,
};
use jni::signature::{Primitive, ReturnType};
use jni::sys::jvalue;
use jni::JNIEnv;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::interp::{encode_units, fmt_float, fmt_float32, infer_elem, ArrayVal, Value};

/// 解释器 `Value::Obj` 持有的 Java 对象引用。
///
/// 常规对象登记在 Kotlin 侧按会话维护的句柄表里（`JavaBridge.handleAlloc`），
/// 这里只记「会话 + 槽位」；克隆共享同一条记录，最后一个引用释放时才归还槽位。
/// 用到对象时在当前局部帧内从表里读出来（局部引用，只在当前 [`scoped`] 帧内有效），
/// 不再为每个对象建、删全局引用。必须跨帧长期持有的少数对象（异常实体、
/// 匿名子类实例的句柄）仍直接持有全局引用。
///
/// lambda 代理额外带一个 `ProxyHook`：闭包捕获的作用域帧里正好抓着这个代理，
/// 「会话 lambda 表 → 闭包 → 帧 → 代理」成了跨 JNI 的引用环，Java GC 看不到 Rust 侧，
/// 永远回收不了。所以改为 Rust 引用计数：最后一个指向代理的 `Value` 释放时，把闭包从
/// 会话 lambda 表里删掉，帧和槽位随之释放。代理一旦以任何形式交给 Java（见
/// [`pin_proxy`]）就永久保留到会话结束；唯一的例外是帧只被这个闭包保住、代理又只
/// 被这一帧持有时，帧结束时把槽位弱化（见 [`ObjRef::weaken`]）：Java 不再持有代理后
/// 可以回收，eval 结束时 Rust 据此释放闭包。
pub struct ObjRef {
    inner: Rc<ObjInner>,
}

struct ObjInner {
    kind: Cell<RefKind>,
    global: RefCell<Option<GlobalRef>>,
    hook: RefCell<Option<ProxyHook>>,
    /// 句柄槽位已弱化：对象由 Kotlin 侧 `WeakReference` 持有，读取要经 `handleGet`。
    weak: Cell<bool>,
    /// [`fast_instance`] 的类判定缓存：bit0=Sb bit1=Map bit2=List bit3=String，
    /// bit4=已判定。对象的 Java 类不会变，判定一次终身有效；
    /// 每次调用省掉 1~4 次 JNI `IsInstanceOf` 跨桥。
    fast_cls: Cell<u8>,
}

#[derive(Clone, Copy, PartialEq)]
enum RefKind {
    /// 句柄表槽位。
    Handle { session: i64, slot: i32 },
    /// 直接持有全局引用。
    Global,
}

struct ProxyHook {
    id: usize,
    /// 代理的接口全名；方法引用的标记对象没有，为 `None`，这类代理不弱化。
    class: Option<String>,
}

impl Drop for ProxyHook {
    fn drop(&mut self) {
        crate::interp::proxy_handle_dropped(self.id);
    }
}

impl Drop for ObjInner {
    fn drop(&mut self) {
        if let RefKind::Handle { session, slot } = self.kind.get() {
            release_slot(session, slot);
        }
    }
}

/// 克隆只增加引用计数，句柄槽位不变。
impl Clone for ObjRef {
    fn clone(&self) -> Self {
        ObjRef {
            inner: Rc::clone(&self.inner),
        }
    }
}

impl From<GlobalRef> for ObjRef {
    fn from(global: GlobalRef) -> Self {
        ObjRef {
            inner: Rc::new(ObjInner {
                kind: Cell::new(RefKind::Global),
                global: RefCell::new(Some(global)),
                hook: RefCell::new(None),
                weak: Cell::new(false),
                fast_cls: Cell::new(0),
            }),
        }
    }
}

thread_local! {
    /// 本线程正在执行的原生调用的 JNIEnv 原始指针，析构归还句柄槽位时用。
    static ENV_PTR: Cell<*mut jni::sys::JNIEnv> = const { Cell::new(std::ptr::null_mut()) };

    /// 没拿到 env 时记下的待归还槽位（会话, 槽位），下次进入原生代码时统一归还。
    static PENDING_RELEASE: RefCell<Vec<(i64, i32)>> = const { RefCell::new(Vec::new()) };

    /// 本线程缓存的句柄表块引用：(会话键, 各块数组)。会话键永不复用，所以缓存的键
    /// 相同就一定是同一个会话；Kotlin 侧不会替换已有的块数组，换会话时整体丢弃。
    static HANDLE_CHUNKS: RefCell<(i64, Vec<Option<GlobalRef>>)> =
        const { RefCell::new((0, Vec::new())) };
}

/// 每块槽位数是 2 的幂，与 Kotlin 侧 `HANDLE_CHUNK` 一致。
const HANDLE_CHUNK_SHIFT: u32 = 10;

/// 进入原生代码：记下本线程的 env，并归还之前攒下的槽位。返回的守卫离开作用域时把记录恢复成
/// 进入前的值，之后的析构只登记到待归还列表，不会在已经离开 JNI 的线程上调用 JNI。
///
/// 必须恢复而不是清空：eval → Java 回调（`forEach` 里跑 lambda）→ `nativeLambdaCall`
/// 是同线程嵌套进入，内层守卫若把记录清空，回到外层 eval 后剩余部分释放的对象
/// 全部被推到待归还列表，外层明明还在原生调用里。
pub fn enter_native(env: &mut JNIEnv) -> EnvGuard {
    let prev = ENV_PTR.with(|p| p.replace(env.get_raw()));
    let pending = PENDING_RELEASE.with(|p| std::mem::take(&mut *p.borrow_mut()));
    for (session, slot) in pending {
        let _ = handle_release(env, session, slot);
    }
    EnvGuard { prev }
}

pub struct EnvGuard {
    prev: *mut jni::sys::JNIEnv,
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        ENV_PTR.with(|p| p.set(self.prev));
    }
}

/// 自检用：当前线程上攒着、还没归还的句柄槽位数。
pub fn pending_release_count() -> usize {
    PENDING_RELEASE.with(|p| p.borrow().len())
}

fn release_slot(session: i64, slot: i32) {
    let ptr = ENV_PTR.with(|p| p.get());
    if ptr.is_null() {
        PENDING_RELEASE.with(|p| p.borrow_mut().push((session, slot)));
        return;
    }
    // SAFETY: 指针来自本线程正在执行的原生调用（守卫还在作用域内），期间线程保持附着。
    let Ok(mut env) = (unsafe { JNIEnv::from_raw(ptr) }) else {
        PENDING_RELEASE.with(|p| p.borrow_mut().push((session, slot)));
        return;
    };
    // 有挂起异常（脚本错误正要抛回 Java）时不能再做 JNI 调用，先记下，下次进入原生代码时归还。
    if env.exception_check().unwrap_or(true) {
        PENDING_RELEASE.with(|p| p.borrow_mut().push((session, slot)));
        return;
    }
    let _ = handle_release(&mut env, session, slot);
}

fn handle_alloc(env: &mut JNIEnv, session: i64, obj: &JObject) -> Result<i32, String> {
    let Some((c, id)) = bridge(env, "handleAlloc", "(JLjava/lang/Object;)I") else {
        return Err("JavaBridge.handleAlloc not found".into());
    };
    match call_static_raw(
        env,
        &c.bridge,
        id,
        ReturnType::Primitive(Primitive::Int),
        &[JValue::Long(session), JValue::Object(obj)],
    ) {
        Ok(JValueOwned::Int(n)) if n >= 0 => Ok(n),
        Ok(JValueOwned::Int(_)) => Err("Java object handle refused: the session is destroyed".into()),
        Ok(_) => Err("handleAlloc did not return an int".into()),
        Err(e) => {
            if let Some(msg) = take_exception_quiet(env, "handleAlloc") {
                return Err(msg);
            }
            Err(format!("handleAlloc: {e}"))
        }
    }
}

/// 归还槽位；会话表已销毁时 Kotlin 侧忽略。
fn handle_release(env: &mut JNIEnv, session: i64, slot: i32) {
    if let Some((c, id)) = bridge(env, "handleRelease", "(JI)V") {
        let _ = call_static_raw(
            env,
            &c.bridge,
            id,
            ReturnType::Primitive(Primitive::Void),
            &[JValue::Long(session), JValue::Int(slot)],
        );
    }
    // 归还只是簿记，失败不影响脚本：槽位越界等异常在这里摘掉，不能留给下一条 JNI 调用。
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

/// 把槽位改成弱持有。
fn handle_weaken(env: &mut JNIEnv, session: i64, slot: i32, lambda: i64) {
    if let Some((c, id)) = bridge(env, "handleWeaken", "(JIJ)V") {
        let _ = call_static_raw(
            env,
            &c.bridge,
            id,
            ReturnType::Primitive(Primitive::Void),
            &[
                JValue::Long(session),
                JValue::Int(slot),
                JValue::Long(lambda),
            ],
        );
    }
}

/// 弱化槽位的对象：Java 仍持有就有，已回收返回 `None`。
fn handle_get<'local>(env: &mut JNIEnv<'local>, session: i64, slot: i32) -> Option<JObject<'local>> {
    let (c, id) = bridge(env, "handleGet", "(JI)Ljava/lang/Object;")?;
    match call_static_raw(
        env,
        &c.bridge,
        id,
        ReturnType::Object,
        &[JValue::Long(session), JValue::Int(slot)],
    )
    .ok()?
    {
        JValueOwned::Object(o) if !o.is_null() => Some(o),
        _ => None,
    }
}

/// 弱化槽位重建代理后改回强持有。
fn handle_set(env: &mut JNIEnv, session: i64, slot: i32, obj: &JObject) {
    if let Some((c, id)) = bridge(env, "handleSet", "(JILjava/lang/Object;)V") {
        let _ = call_static_raw(
            env,
            &c.bridge,
            id,
            ReturnType::Primitive(Primitive::Void),
            &[JValue::Long(session), JValue::Int(slot), JValue::Object(obj)],
        );
    }
}

/// 收割已回收的弱化槽位，返回 (lambda id, 槽位) 对。
pub fn handle_collect_weak(env: &mut JNIEnv, session: i64) -> Vec<(usize, i32)> {
    let Some((c, id)) = bridge(env, "handleCollectWeak", "(J)[J") else {
        return Vec::new();
    };
    let Ok(JValueOwned::Object(arr)) = call_static_raw(
        env,
        &c.bridge,
        id,
        ReturnType::Object,
        &[JValue::Long(session)],
    ) else {
        return Vec::new();
    };
    let arr = unsafe { JLongArray::from_raw(arr.as_raw()) };
    let len = env.get_array_length(&arr).unwrap_or(0) as usize;
    let mut buf = vec![0i64; len];
    if len > 0 && env.get_long_array_region(&arr, 0, &mut buf).is_err() {
        return Vec::new();
    }
    buf.chunks_exact(2)
        .map(|p| (p[0] as usize, p[1] as i32))
        .collect()
}

/// 会话结束时清掉它的句柄表（整表丢弃，不再逐个归还）。`session` 是会话键。
pub fn handle_destroy(env: &mut JNIEnv, session: i64) {
    // 会话可能在错误正抛回 Java 的途中释放（最后一个入口退出）：挂起异常先摘下来，
    // 清完表再放回去，不能在有挂起异常时做静态调用。
    let pending = match env.exception_occurred() {
        Ok(e) if !e.is_null() => {
            let _ = env.exception_clear();
            Some(e)
        }
        _ => None,
    };
    if let Some((c, id)) = bridge(env, "handleDestroy", "(J)V") {
        let _ = call_static_raw(
            env,
            &c.bridge,
            id,
            ReturnType::Primitive(Primitive::Void),
            &[JValue::Long(session)],
        );
    }
    let _ = take_exception_quiet(env, "handleDestroy");
    if let Some(e) = pending {
        let _ = env.throw(e);
    }
    HANDLE_CHUNKS.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 == session {
            *c = (0, Vec::new());
        }
    });
}

/// 取第 `n` 块的数组引用并缓存到本线程。
fn handle_chunk(env: &mut JNIEnv, session: i64, n: usize) -> Option<GlobalRef> {
    let arr = call_bridge(
        env,
        "handleChunk",
        "(JI)Ljava/lang/Object;",
        &[JValue::Long(session), JValue::Int(n as i32)],
        "handleChunk",
    )
    .ok()?;
    // 表已销毁（或块下标越界）时 Kotlin 返回 null：不能缓存，更不能对它取元素——
    // ART 上对 null 数组调用 GetObjectArrayElement 会直接中止进程。
    if arr.is_null() {
        let _ = env.exception_clear();
        return None;
    }
    let g = env.new_global_ref(&arr).ok();
    let _ = env.exception_clear();
    g
}

/// 从句柄表读出对象（局部引用，只在当前局部帧内有效）。
fn handle_load<'local>(env: &mut JNIEnv<'local>, session: i64, slot: i32) -> JObject<'local> {
    let n = (slot >> HANDLE_CHUNK_SHIFT) as usize;
    let raw = HANDLE_CHUNKS.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 != session {
            *c = (session, Vec::new());
        }
        if c.1.len() <= n {
            c.1.resize(n + 1, None);
        }
        if c.1[n].is_none() {
            c.1[n] = handle_chunk(env, session, n);
        }
        c.1[n].as_ref().map(|g| g.as_raw())
    });
    match raw {
        Some(raw) => {
            // SAFETY: 块数组仍由本线程缓存持有，调用期间不会被释放。
            let arr = unsafe { JObjectArray::from_raw(raw) };
            env.get_object_array_element(&arr, slot & ((1 << HANDLE_CHUNK_SHIFT) - 1))
                .unwrap_or_else(|_| JObject::null())
        }
        None => JObject::null(),
    }
}

impl ObjRef {
    /// [`fast_instance`] 的类判定：首次跨 JNI 查一次（对象的 Java 类不会变，
    /// 判定终身有效），之后读缓存。返回位含义见 [`ObjInner::fast_cls`]。
    pub(crate) fn fast_flags(&self, env: &mut JNIEnv, obj: &JObject, f: &FastIds) -> u8 {
        let c = self.inner.fast_cls.get();
        if c & 0x10 != 0 {
            return c & 0x0F;
        }
        let mut r = 0u8;
        if env.is_instance_of(obj, &f.sb).unwrap_or(false) {
            r |= 1;
        }
        if env.is_instance_of(obj, &f.map).unwrap_or(false) {
            r |= 2;
        }
        if env.is_instance_of(obj, &f.list).unwrap_or(false) {
            r |= 4;
        }
        if env.is_instance_of(obj, &f.string).unwrap_or(false) {
            r |= 8;
        }
        self.inner.fast_cls.set(r | 0x10);
        r
    }

    /// 把局部引用登记进当前会话的句柄表。
    pub fn from_local(env: &mut JNIEnv, obj: &JObject) -> Result<ObjRef, String> {
        let session = current_session();
        let slot = handle_alloc(env, session, obj)?;
        Ok(ObjRef {
            inner: Rc::new(ObjInner {
                kind: Cell::new(RefKind::Handle { session, slot }),
                global: RefCell::new(None),
                hook: RefCell::new(None),
                weak: Cell::new(false),
                fast_cls: Cell::new(0),
            }),
        })
    }

    /// 当前局部帧内的对象引用；只能在 [`scoped`] 帧内使用。
    ///
    /// 弱化的槽位经 Kotlin 读取；对象已被回收时按 lambda id 重建代理。重建失败时
    /// 把原因抛给宿主并返回 null——这些调用点（快路径、数组探测、`==`）没有上报通道，
    /// 至少要清掉挂起异常并留下日志，不能让之后的 JNI 调用全部失败。
    pub fn load<'local>(&self, env: &mut JNIEnv<'local>) -> JObject<'local> {
        match self.load_res(env) {
            Ok(o) => o,
            Err(e) => {
                crate::log_error(env, &format!("rbsh: {e}"));
                JObject::null()
            }
        }
    }

    /// 同 [`ObjRef::load`]，失败（弱化槽位的代理重建不出来）时返回错误而不是 null。
    pub fn load_res<'local>(&self, env: &mut JNIEnv<'local>) -> Result<JObject<'local>, String> {
        match self.inner.kind.get() {
            RefKind::Handle { session, slot } => {
                if !self.inner.weak.get() {
                    return Ok(handle_load(env, session, slot));
                }
                let Some((id, Some(class))) = self
                    .inner
                    .hook
                    .borrow()
                    .as_ref()
                    .map(|h| (h.id, h.class.clone()))
                else {
                    return Ok(JObject::null());
                };
                Ok(match handle_get(env, session, slot) {
                    Some(o) => o,
                    None => match make_proxy_raw(env, session, id as i64, &class) {
                        Ok(o) => {
                            handle_set(env, session, slot, &o);
                            self.inner.weak.set(false);
                            o
                        }
                        Err(e) => {
                            return Err(format!(
                                "failed to rebuild the collected lambda proxy: {e}"
                            ))
                        }
                    },
                })
            }
            RefKind::Global => Ok(self
                .inner
                .global
                .borrow()
                .as_ref()
                .map(global_obj)
                .unwrap_or_else(JObject::null)),
        }
    }

    /// 把句柄槽位改成弱持有：之后 Java 不再强持有这个代理，没人用时可被回收；
    /// Rust 仍持有这个引用期间槽位不变。只对脚本 lambda 的代理有效。
    pub fn weaken(&self, env: &mut JNIEnv) {
        let RefKind::Handle { session, slot } = self.inner.kind.get() else {
            return;
        };
        let Some((id, class)) = self.inner.hook.borrow().as_ref().map(|h| (h.id, h.class.clone())) else {
            return;
        };
        if class.is_none() || self.inner.weak.get() {
            return;
        }
        handle_weaken(env, session, slot, id as i64);
        self.inner.weak.set(true);
    }

    /// 全局引用副本；对象需要跨帧长期持有时用。
    pub fn to_global(&self, env: &mut JNIEnv) -> Result<GlobalRef, String> {
        if let RefKind::Global = self.inner.kind.get() {
            if let Some(g) = self.inner.global.borrow().as_ref() {
                return Ok(GlobalRef::clone(g));
            }
        }
        let obj = self.load_res(env)?;
        if obj.is_null() {
            return Err("Java object is no longer available".into());
        }
        let r = env.new_global_ref(&obj);
        let _ = env.exception_clear();
        r.map_err(|e| format!("new_global_ref: {e}"))
    }

    /// 给 lambda 代理挂上释放钩子，之后所有克隆共享同一个钩子。
    /// `class` 是代理接口的全名，重建代理时用；方法引用的标记对象传 `None`。
    pub fn with_proxy_hook(self, id: usize, class: Option<String>) -> ObjRef {
        *self.inner.hook.borrow_mut() = Some(ProxyHook { id, class });
        self
    }

    /// 这是脚本 lambda 的代理时返回其 lambda id。
    pub fn proxy_id(&self) -> Option<usize> {
        self.inner.hook.borrow().as_ref().map(|h| h.id)
    }

    /// 指向同一个对象的 `ObjRef` 个数（含自己）。
    pub fn ref_count(&self) -> usize {
        Rc::strong_count(&self.inner)
    }

    /// 帧里共有 `in_frame` 个 `Value` 指向这个代理时，帧外是否还有持有者。
    pub fn proxy_held_outside(&self, in_frame: usize) -> bool {
        self.inner.hook.borrow().is_some() && Rc::strong_count(&self.inner) > in_frame
    }
}

/// `v` 若是脚本 lambda 的代理，标记为「已逃逸」：之后即使 Rust 侧不再持有它，闭包也保留到
/// 会话结束。任何把值交给 Java 的路径（实参、字段 / 数组元素写入、注册表、回传宿主）
/// 都必须先调用它，宁可多留也不少留。
pub fn pin_proxy(v: &Value) {
    if let Value::Obj(g) = v {
        if let Some(id) = g.proxy_id() {
            crate::interp::pin_lambda(id);
        }
    }
}

thread_local! {
    /// 当前线程正在执行的会话键（[`crate::interp::Session::key`]，单调递增、永不复用）：
    /// 句柄表的会话、lambda / 脚本回调标记对象里记的都是它。
    static CURRENT_SESSION: Cell<i64> = const { Cell::new(0) };

    /// 当前线程最外层入口的原生句柄（裸地址），只有 `nativeSuspend` /
    /// `nativeResume` 用它定位会话内存；它只在入口守卫存活期间有效，不交给 Java。
    static CURRENT_RAW: Cell<i64> = const { Cell::new(0) };

    /// 最近一次错误的 Java 异常对象，供 catch 绑定真实 Throwable。
    static LAST_THROWABLE: RefCell<Option<GlobalRef>> = const { RefCell::new(None) };
}

/// 注册表里的 Value 含 `Rc`（非 Send）。这里用 unsafe 包装后放进全局表：
/// Kotlin 侧用闸门把所有原生入口串行化了，同一时刻只有一个线程在读写这些值，
/// 实际不会并发访问 `Rc`。不能把注册表留在 thread_local —— 脚本对象被 Host
/// 在另一个线程回调（Thread / Handler）时，thread_local 里查不到，
/// 会抛 "script object is no longer valid" 把宿主进程打崩。
struct SharedValue(Value);
unsafe impl Send for SharedValue {}

#[derive(Default)]
struct SessionRegistry {
    /// 方法引用（`String::toUpperCase` 等），负 id 表示第几条。
    method_refs: Vec<(SharedValue, String)>,
    /// 方法引用的去重索引：(目标身份, 方法名) → id。同一个引用反复求值
    /// （REPL 重跑、循环里取 `obj::method`）时复用同一条，表不再只增不减。
    method_ref_index: HashMap<(usize, String), i64>,
    /// 脚本实例对象存入 Java 容器时的注册表，键为实例指针。
    objects: HashMap<i64, SharedValue>,
}

/// 按会话归属的注册表。跨线程共享，会话销毁时整体移除。
static REGISTRIES: OnceLock<Mutex<HashMap<i64, SessionRegistry>>> = OnceLock::new();

fn registries() -> &'static Mutex<HashMap<i64, SessionRegistry>> {
    REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 在「当前会话」的注册表上执行一次操作。
fn with_registry<R>(f: impl FnOnce(&mut SessionRegistry) -> R) -> R {
    let session = current_session();
    let mut all = registries().lock().unwrap_or_else(|e| e.into_inner());
    f(all.entry(session).or_default())
}

/// 会话销毁时调用：清掉该会话的注册表，避免实例指针被复用后串到别的会话。
pub fn clear_session_registries(session: i64) {
    let mut all = registries().lock().unwrap_or_else(|e| e.into_inner());
    all.remove(&session);
    drop(all);
    clear_session_subclasses(session);
}

// ---------------------------------------------------------------- 子类 token
//
// 「匿名继承 Java 类」的生成类实例不属于任何脚本类，只有 token 能把它和
// 脚本闭包对上号。token 必须进程内单调：旧实例 detach 后残留的回调若按
// 会话内计数复用，会串到新实例上。

/// 下一个可用的子类 token。0 保留给「尚未绑定 / 已 detach」。
static NEXT_SUBCLASS_TOKEN: AtomicI64 = AtomicI64::new(1);

struct SubclassEntry {
    /// 所属会话句柄，反向 JNI 入口据此校验调用方身份。
    session: i64,
    /// 方法名 → 闭包 id。构造完成前为空表。
    methods: HashMap<String, usize>,
    /// 生成类实例本身，供后续 super 槽等能力使用。
    inst: Option<SharedValue>,
}

static SUBCLASSES: OnceLock<Mutex<HashMap<i64, SubclassEntry>>> = OnceLock::new();

fn subclasses() -> &'static Mutex<HashMap<i64, SubclassEntry>> {
    SUBCLASSES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 分配一个进程内唯一的子类 token。
pub fn new_subclass_token() -> i64 {
    NEXT_SUBCLASS_TOKEN.fetch_add(1, Ordering::SeqCst)
}

/// 登记 token 与空方法表：父类构造器里的回调此时查不到闭包，只能走默认值。
pub fn register_subclass(token: i64, session: i64) {
    let mut all = subclasses().lock().unwrap_or_else(|e| e.into_inner());
    all.insert(
        token,
        SubclassEntry {
            session,
            methods: HashMap::new(),
            inst: None,
        },
    );
}

/// 绑定生成类实例（`makeSubclass` 返回之后）。
pub fn bind_subclass_instance(token: i64, rc: &Rc<RefCell<crate::interp::ScriptInstance>>) {
    let mut all = subclasses().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = all.get_mut(&token) {
        e.inst = Some(SharedValue(Value::ScriptObj(rc.clone())));
    }
}

/// 回填方法表（闭包注册之后）。
pub fn set_subclass_methods(token: i64, methods: HashMap<String, usize>) {
    let mut all = subclasses().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = all.get_mut(&token) {
        e.methods = methods;
    }
}

/// 查 token → 方法名对应的闭包 id，并校验会话归属。
pub fn subclass_method(token: i64, session: i64, name: &str) -> Option<usize> {
    let all = subclasses().lock().unwrap_or_else(|e| e.into_inner());
    let e = all.get(&token)?;
    if e.session != session {
        return None;
    }
    e.methods.get(name).copied()
}

/// 撤销 token（构造失败时回收，避免残留一条永远查不到闭包的表项）。
pub fn unregister_subclass(token: i64) {
    let mut all = subclasses().lock().unwrap_or_else(|e| e.into_inner());
    all.remove(&token);
}

/// 会话销毁：清掉该会话的全部 token。
fn clear_session_subclasses(session: i64) {
    let mut all = subclasses().lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|_, e| e.session != session);
}

/// 注册一个方法引用，返回其负 id（`-1` 表示第 0 条）。
///
/// 脚本实例按实例身份 + 方法名去重；Java 对象没有稳定身份（同一个对象每次回到脚本
/// 都是新槽位），按方法名分组后用 `IsSameObject` 与已登记的目标比对去重；
/// 其它目标（如类引用）每次都新建。
pub fn register_method_ref(env: &mut JNIEnv, target: Value, name: String) -> i64 {
    // 注册表按裸指针记身份并长期持有该值，代理进表后按逃逸处理。
    pin_proxy(&target);
    let ident = match &target {
        Value::ScriptObj(r) => Some(Rc::as_ptr(r) as *const u8 as usize),
        _ => None,
    };
    with_registry(|r| {
        if let Some(ident) = ident {
            let key = (ident, name.clone());
            if let Some(id) = r.method_ref_index.get(&key) {
                return *id;
            }
            let id = -(r.method_refs.len() as i64) - 1;
            r.method_refs.push((SharedValue(target), name));
            r.method_ref_index.insert(key, id);
            return id;
        }
        if let Value::Obj(cur) = &target {
            let hit = r.method_refs.iter().position(|(t, n)| match &t.0 {
                Value::Obj(g) => n == &name && same_object(env, g, cur),
                _ => false,
            });
            if let Some(i) = hit {
                return -(i as i64) - 1;
            }
        }
        let id = -(r.method_refs.len() as i64) - 1;
        r.method_refs.push((SharedValue(target), name));
        id
    })
}

/// 按负 id 取回方法引用。
pub fn method_ref_by_id(id: i64) -> Option<(Value, String)> {
    method_ref_inner(id)
}

/// lambda 标记对象回到脚本时，把负 id 还原成方法引用值。
pub fn method_ref_value_by_id(id: i64) -> Option<Value> {
    method_ref_inner(id).map(|(target, name)| Value::MethodRef(Box::new(target), name))
}

fn method_ref_inner(id: i64) -> Option<(Value, String)> {
    if id >= 0 {
        return None;
    }
    with_registry(|r| {
        r.method_refs
            .get((-id - 1) as usize)
            .map(|(t, n)| (t.0.clone(), n.clone()))
    })
}

/// 指针低 48 位掩码：Android 堆指针可能带 MTE/TBI 高位标签，
/// 直接转 i64 会变成负数，与「方法引用用负 id」的约定冲突。
const ADDR_MASK: usize = 0x0000_FFFF_FFFF_FFFF;

/// 登记一个脚本实例，返回其 id（实例指针低 48 位），同一实例多次登记 id 不变。
pub fn register_script_obj(rc: &Rc<RefCell<crate::interp::ScriptInstance>>) -> i64 {
    let id = (Rc::as_ptr(rc) as usize & ADDR_MASK) as i64;
    with_registry(|r| {
        r.objects
            .entry(id)
            .or_insert_with(|| SharedValue(Value::ScriptObj(rc.clone())));
    });
    id
}

/// 按 id 取回脚本实例。
pub fn script_obj_by_id(id: i64) -> Option<Value> {
    with_registry(|r| r.objects.get(&id).map(|v| v.0.clone()))
}

/// 取出最近保留的异常对象（catch 绑定时使用）。
pub fn take_throwable() -> Option<GlobalRef> {
    LAST_THROWABLE.with(|c| c.borrow_mut().take())
}

/// 清掉保留的异常对象。
pub fn clear_throwable() {
    LAST_THROWABLE.with(|c| *c.borrow_mut() = None);
}

/// 把脚本 `throw` 的对象保留为最近一次错误的异常实体。
/// 抛的不是对象（字符串、数字等）时必须清掉之前残留的实体：那可能是某次被吞掉的
/// Java 调用错误留下的，不清的话外层 catch 会把它绑到变量上，而不是脚本抛出的值。
pub fn keep_throwable(env: &mut JNIEnv, v: &Value) {
    // 异常实体会经 JNI 抛给 Java，代理一旦走到这里就按逃逸处理。
    pin_proxy(v);
    // 异常实体要跨调用保留，单独建一个全局引用，不依赖句柄表。
    let g = scoped(env, 4, |env| match v {
        Value::Obj(g) => g.to_global(env),
        _ => Err(String::new()),
    })
    .ok();
    LAST_THROWABLE.with(|c| *c.borrow_mut() = g);
}

/// 放回一个之前取出的异常对象（资源关闭时恢复 body 的异常）。
pub fn put_throwable(g: GlobalRef) {
    LAST_THROWABLE.with(|c| *c.borrow_mut() = Some(g));
}

/// 把 `suppressed` 挂到 `primary` 的 suppressed 列表上（对应 `Throwable.addSuppressed`）。
///
/// try-with-resources 里 close 抛出的异常不能覆盖主异常，只能作为 suppressed 附上去；
/// 同一对象自我压制会被 Java 拒绝（IllegalArgumentException），这里直接跳过。
pub fn add_suppressed(env: &mut JNIEnv, primary: &GlobalRef, suppressed: &GlobalRef) {
    if env
        .is_same_object(global_obj(primary), global_obj(suppressed))
        .unwrap_or(false)
    {
        return;
    }
    let p = global_obj(primary);
    let s = global_obj(suppressed);
    let _ = env.call_method(
        p,
        "addSuppressed",
        "(Ljava/lang/Throwable;)V",
        &[JValue::Object(&s)],
    );
    // addSuppressed 自己也可能抛（只读栈等极端情况），清掉避免污染后续 catch。
    clear_pending(env);
}

pub fn set_current_session(h: i64) {
    CURRENT_SESSION.with(|c| c.set(h));
}

pub fn current_session() -> i64 {
    CURRENT_SESSION.with(|c| c.get())
}

pub fn set_current_raw(h: i64) {
    CURRENT_RAW.with(|c| c.set(h));
}

/// 当前线程入口守卫登记的原生句柄；0 表示不在任何会话入口内。
pub fn current_raw() -> i64 {
    CURRENT_RAW.with(|c| c.get())
}

const BRIDGE: &str = "me/lengyu/rbsh/engine/JavaBridge";

const SIG_NEW: &str = "(Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_INVOKE: &str = "(Ljava/lang/Object;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_STATIC: &str = "(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_STATIC_FIELD: &str = "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/Object;";
const SIG_FIELD: &str = "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/Object;";
const SIG_TO_STRING: &str = "()Ljava/lang/String;";
const SIG_IS_CLASS: &str = "(Ljava/lang/String;)Z";
const SIG_BOX_ARRAY: &str = "(Ljava/lang/Object;)[Ljava/lang/Object;";
const SIG_IS_INSTANCE: &str = "(Ljava/lang/Object;Ljava/lang/String;)Z";
const SIG_ITERATE: &str = "(Ljava/lang/Object;)[Ljava/lang/Object;";
const SIG_SET_FIELD: &str =
    "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_SET_STATIC: &str =
    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_TYPE_PARAMS: &str = "(Ljava/lang/String;)[Ljava/lang/String;";
const SIG_GENERIC_METHOD: &str =
    "(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;)[Ljava/lang/String;";
const SIG_GENERIC_CTOR: &str =
    "(Ljava/lang/String;[Ljava/lang/String;)[Ljava/lang/String;";
const SIG_GENERIC_FIELD: &str =
    "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;";
const SIG_IS_ASSIGNABLE: &str = "(Ljava/lang/String;Ljava/lang/String;)Z";
const SIG_SUPERTYPE: &str =
    "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;";
const SIG_CLASS_OBJECT: &str = "(Ljava/lang/String;)Ljava/lang/Object;";
const SIG_HAS_STATIC: &str = "(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Object;)Z";
const SIG_HAS_METHOD: &str = "(Ljava/lang/String;Ljava/lang/String;)Z";
const SIG_IS_INTERFACE: &str = "(Ljava/lang/String;)Z";
const SIG_FUNCTIONAL_ARITY: &str = "(Ljava/lang/String;)I";
const SIG_MAKE_PROXY: &str = "(JJLjava/lang/String;)Ljava/lang/Object;";
const SIG_MAKE_SUBCLASS: &str =
    "(JLjava/lang/String;Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;J[Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_IS_FINAL: &str = "(Ljava/lang/String;)Z";
const SIG_TYPE_TAG: &str = "(Ljava/lang/Object;)I";
/// 返回 `RetHolder` 的几个 bridge 方法，签名与各自不带 `Ret` 的版本相同。
const SIG_INVOKE_RET: &str = "(Ljava/lang/Object;Ljava/lang/String;[Ljava/lang/Object;)Lme/lengyu/rbsh/engine/RetHolder;";
const SIG_STATIC_RET: &str = "(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Object;)Lme/lengyu/rbsh/engine/RetHolder;";
const SIG_NEW_RET: &str = "(Ljava/lang/String;[Ljava/lang/Object;)Lme/lengyu/rbsh/engine/RetHolder;";
const SIG_FIELD_RET: &str = "(Ljava/lang/Object;Ljava/lang/String;)Lme/lengyu/rbsh/engine/RetHolder;";
const SIG_STATIC_FIELD_RET: &str = "(Ljava/lang/String;Ljava/lang/String;)Lme/lengyu/rbsh/engine/RetHolder;";
const SIG_CLASS_META: &str = "(Ljava/lang/String;)[Ljava/lang/String;";
const SIG_METHOD_META: &str = "(Ljava/lang/String;Ljava/lang/String;)[Ljava/lang/String;";

/// `intValue()` 的返回类型，拆箱时反复用到。
const INT: ReturnType = ReturnType::Primitive(Primitive::Int);

/// 把 GlobalRef 转成当前栈帧可用的 JObject。
fn global_obj<'local>(g: &GlobalRef) -> JObject<'local> {
    unsafe { JObject::from_raw(g.as_obj().as_raw()) }
}

/// 脚本字符串 → `java.lang.String`，按内部表示精确还原 UTF-16（见 `interp::SURR_BASE`）。
fn new_string<'local>(env: &mut JNIEnv<'local>, s: &str) -> Result<JString<'local>, String> {
    if !s.chars().any(|c| crate::interp::in_reserved(c as u32)) {
        return env.new_string(s).map_err(|e| e.to_string());
    }
    let units = crate::interp::str_units(s);
    let raw = env.get_raw();
    // SAFETY: `units` 在调用期间有效，长度正确；NewString 会复制内容。
    let j = unsafe {
        ((**raw).NewString.unwrap())(raw, units.as_ptr(), units.len() as jni::sys::jsize)
    };
    if j.is_null() {
        return Err("java.lang.OutOfMemoryError: NewString failed".into());
    }
    // SAFETY: j 是刚创建的局部引用，交给 JString 在当前帧内管理。
    Ok(unsafe { JString::from_raw(j) })
}

/// `java.lang.String` → 脚本字符串的内部表示。Java 字符串是 UTF-16，允许孤立代理项，
/// 必须按码元读出再编码（见 `interp::encode_units`）；经 Modified UTF-8 的
/// `env.get_string` 走一遍会把它们变成替换字符。
fn get_string(env: &mut JNIEnv, s: &JString) -> Result<String, String> {
    let raw = env.get_raw();
    // SAFETY: `s` 是有效的 java.lang.String；GetStringLength / GetStringRegion 不分配内存，
    // 没有需要释放的指针。
    let len: jni::sys::jsize =
        unsafe { ((**raw).GetStringLength.unwrap())(raw, s.as_raw().cast()) };
    if env.exception_check().unwrap_or(true) {
        return Err("java.lang.String.length failed".into());
    }
    let mut units: Vec<u16> = vec![0; len.max(0) as usize];
    if len > 0 {
        unsafe {
            ((**raw).GetStringRegion.unwrap())(
                raw,
                s.as_raw().cast(),
                0,
                len,
                units.as_mut_ptr(),
            )
        };
        if env.exception_check().unwrap_or(true) {
            return Err("java.lang.String.getChars failed".into());
        }
    }
    Ok(crate::interp::encode_units(&units))
}

/// 桥接上下文，即错误消息的前缀。
///
/// 只在出错时才拼成完整句子：成功路径上只借用各个片段，不再每次调用都
/// `format!` 出一个马上就丢弃的 String。
#[derive(Clone, Copy)]
enum Ctx<'a> {
    Text(&'a str),
    Pair(&'static str, &'a str),
    Quad(&'static str, &'a str, &'static str, &'a str),
}

impl<'a> From<&'a str> for Ctx<'a> {
    fn from(s: &'a str) -> Self {
        Ctx::Text(s)
    }
}

impl std::fmt::Display for Ctx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ctx::Text(s) => f.write_str(s),
            Ctx::Pair(a, b) => write!(f, "{a}{b}"),
            Ctx::Quad(a, b, c, d) => write!(f, "{a}{b}{c}{d}"),
        }
    }
}

/// 取出挂起的 Java 异常并清空，返回其描述（同时保留异常对象）。
fn take_exception<'a>(env: &mut JNIEnv, ctx: impl Into<Ctx<'a>>) -> Option<String> {
    take_exception_impl(env, ctx.into(), true)
}

/// 取出挂起的 Java 异常但丢弃对象（内部探测用，避免污染 catch 绑定）。
fn take_exception_quiet<'a>(env: &mut JNIEnv, ctx: impl Into<Ctx<'a>>) -> Option<String> {
    take_exception_impl(env, ctx.into(), false)
}

fn take_exception_impl(env: &mut JNIEnv, ctx: Ctx<'_>, keep: bool) -> Option<String> {
    let thrown = match env.exception_occurred() {
        Ok(t) => t,
        Err(_) => return None,
    };
    if thrown.is_null() {
        return None;
    }
    let _ = env.exception_clear();
    let obj: JObject = thrown.into();
    if keep {
        if let Ok(g) = env.new_global_ref(&obj) {
            LAST_THROWABLE.with(|c| *c.borrow_mut() = Some(g));
        }
    }
    Some(call_to_string(env, &obj).unwrap_or_else(|| ctx.to_string()))
}

/// 宿主是否打开了每次 eval 的 `[timing]` 日志（`NativeBsh.timingLog`）。
pub fn timing_log_enabled(env: &mut JNIEnv) -> bool {
    let cls = match env.find_class("me/lengyu/rbsh/engine/NativeBsh") {
        Ok(c) => c,
        Err(_) => {
            let _ = env.exception_clear();
            return false;
        }
    };
    let on = matches!(
        env.get_static_field(&cls, "timingLog", "Z"),
        Ok(JValueOwned::Bool(b)) if b != 0
    );
    clear_pending(env);
    on
}

fn call_to_string(env: &mut JNIEnv, obj: &JObject) -> Option<String> {
    let got = call_to_string_inner(env, obj);
    if got.is_none() {
        // `toString()` 自身抛出时 JNI 只返回 Err，挂起异常必须在这里清掉，
        // 否则下一次 `call_bridge` 会把它当成那一次调用的错误。
        clear_pending(env);
    }
    got
}

fn call_to_string_inner(env: &mut JNIEnv, obj: &JObject) -> Option<String> {
    let v = env.call_method(obj, "toString", SIG_TO_STRING, &[]).ok()?;
    let ret = match v {
        JValueOwned::Object(o) => o,
        _ => return None,
    };
    if ret.is_null() {
        return None;
    }
    let js: JString = ret.into();
    get_string(env, &js).ok()
}

fn take_obj(ret: JValueOwned) -> JObject {
    match ret {
        JValueOwned::Object(o) => o,
        _ => JObject::null(),
    }
}

/// `with_local_frame` 需要的错误类型：把 JNI 错误统一成字符串。
struct MsgErr(String);

impl From<jni::errors::Error> for MsgErr {
    fn from(e: jni::errors::Error) -> Self {
        MsgErr(e.to_string())
    }
}

impl From<String> for MsgErr {
    fn from(e: String) -> Self {
        MsgErr(e)
    }
}

/// 在一层 JNI 局部引用帧内执行。
///
/// 脚本整段执行只在进入/离开 JNI 时各有一层帧，循环里每次 Java 调用产生的
/// 局部引用（方法名、实参数组、装箱值、返回值）如果不主动释放，会一直累积到
/// 脚本结束，几十万次调用后拖慢 GC 甚至耗尽引用表。这里让每次调用自带一层帧。
fn scoped<T, F>(env: &mut JNIEnv, capacity: i32, f: F) -> Result<T, String>
where
    F: FnOnce(&mut JNIEnv) -> Result<T, String>,
{
    env.with_local_frame(capacity, |e| f(e).map_err(MsgErr::from))
        .map_err(|MsgErr(m)| m)
}

// ------------------------------------------------------------ JNI 句柄缓存
//
// 每次 Java 调用原本都要 `find_class` + `GetStaticMethodID` + 包装类
// `find_class` + `GetMethodID`。JavaBridge 与包装类都是固定类、签名是常量，
// 循环里几十万次调用时这些字符串查找占了大头，因此缓存成进程级全局表。

/// 数值装箱用的包装类：类引用 + `valueOf` 静态方法 + 拆箱方法。
///
/// 装箱走 `valueOf` 而不是构造器：`Integer.valueOf` 等对 -128..127 有缓存，
/// 循环变量、数组下标这类小值不再每次新分配对象。
struct Wrapper {
    cls: GlobalRef,
    value_of: JStaticMethodID,
    value: JMethodID,
}

struct Cache {
    bridge: GlobalRef,
    /// JavaBridge 静态方法 ID，键为方法名（各方法名在这里唯一）。
    ids: Mutex<HashMap<String, JStaticMethodID>>,
    boolean: Option<Wrapper>,
    int: Option<Wrapper>,
    long: Option<Wrapper>,
    double: Option<Wrapper>,
    float: Option<Wrapper>,
    char: Option<Wrapper>,
    byte: Option<Wrapper>,
    short: Option<Wrapper>,
    /// 类名 → 全局类引用；`None` 表示这个类名 JNI 找不到。
    /// 条目数达到 [`CLASS_CACHE_LIMIT`] 后整表清空，见该常量的说明。
    classes: Mutex<HashMap<String, Option<GlobalRef>>>,
    /// Java 类的不变事实（有无某方法、是否接口、可赋值性），
    /// 键为用 `\u{1}` 连接的参数，值为结论。
    facts: Mutex<HashMap<String, bool>>,
    /// `RetHolder` 的 `tag` / `value` 字段 ID。
    ret_fields: OnceLock<(JFieldID, JFieldID)>,
    /// 高频实例方法的方法 ID（[`fast_instance`]），`None` 表示初始化失败、快路径不可用。
    fast: OnceLock<Option<FastIds>>,
}

static CACHE: OnceLock<Cache> = OnceLock::new();

/// 类引用缓存的条目上限。每条命中项持有一个 JNI 全局引用，而 ART 的全局引用表有上限
/// （约 5 万个），脚本不断生成新的类名去加载时无上限的缓存会把它耗尽，之后所有
/// `FindClass` 都失败。超限后整表清空重建：只是多几次 `FindClass`，不影响结果。
const CLASS_CACHE_LIMIT: usize = 4096;

/// `StringBuilder` / `List` 上几个高频实例方法的方法 ID。
///
/// `call_method` 带 `JMethodID` 时不再经过 `JavaBridge.invoke`（建字符串、建实参数组、
/// 解析类、匹配重载、`Method.invoke`），循环里的 `sb.append` / `list.get` 省掉大半开销。
/// 方法 ID 从声明类上取，调用时 JNI 仍按实例的真实类型做虚分派。
struct FastIds {
    /// `java.lang.StringBuilder`，兼作 `IsInstanceOf` 判定。
    sb: GlobalRef,
    sb_append_str: JMethodID,
    sb_append_int: JMethodID,
    sb_append_long: JMethodID,
    sb_append_char: JMethodID,
    sb_append_bool: JMethodID,
    sb_append_double: JMethodID,
    sb_append_float: JMethodID,
    sb_append_obj: JMethodID,
    /// `new StringBuilder()` / `new StringBuilder(String)`。
    sb_ctor: JMethodID,
    sb_ctor_str: JMethodID,
    sb_to_string: JMethodID,
    /// `AbstractStringBuilder.length()`：`GetMethodID` 可命中继承的公开方法。
    sb_length: JMethodID,
    /// `java.util.List` 接口，兼作 `IsInstanceOf` 判定。
    list: GlobalRef,
    list_size: JMethodID,
    list_is_empty: JMethodID,
    list_get: JMethodID,
    list_add: JMethodID,
    /// `java.lang.String`（final，按类判定即可）。
    string: GlobalRef,
    string_length: JMethodID,
    string_char_at: JMethodID,
    /// `java.util.Map` 接口，兼作 `IsInstanceOf` 判定。
    map: GlobalRef,
    map_put: JMethodID,
    map_get: JMethodID,
    map_size: JMethodID,
}

const SIG_SB_APPEND: &str = "Ljava/lang/StringBuilder;";
const SIG_LIST_GET: &str = "(I)Ljava/lang/Object;";
const SIG_LIST_ADD: &str = "(Ljava/lang/Object;)Z";
const SIG_MAP_PUT: &str = "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;";
const SIG_MAP_GET: &str = "(Ljava/lang/Object;)Ljava/lang/Object;";

fn fast_ids(env: &mut JNIEnv) -> Option<&'static FastIds> {
    let c = cache(env)?;
    if let Some(f) = c.fast.get() {
        return f.as_ref();
    }
    let _ = c.fast.set(build_fast_ids(env));
    c.fast.get().and_then(|f| f.as_ref())
}

fn build_fast_ids(env: &mut JNIEnv) -> Option<FastIds> {
    fn method(env: &mut JNIEnv, cls: &JClass, name: &str, sig: &str) -> Option<JMethodID> {
        match env.get_method_id(cls, name, sig) {
            Ok(id) => Some(id),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        }
    }
    fn find<'a>(env: &mut JNIEnv<'a>, name: &str) -> Option<JClass<'a>> {
        match env.find_class(name) {
            Ok(c) => Some(c),
            Err(_) => {
                let _ = env.exception_clear();
                None
            }
        }
    }
    let sb = find(env, "java/lang/StringBuilder")?;
    let list = find(env, "java/util/List")?;
    let string = find(env, "java/lang/String")?;
    let map = find(env, "java/util/Map")?;
    let ids = FastIds {
        sb_append_str: method(env, &sb, "append", &format!("(Ljava/lang/String;){SIG_SB_APPEND}"))?,
        sb_append_int: method(env, &sb, "append", &format!("(I){SIG_SB_APPEND}"))?,
        sb_append_long: method(env, &sb, "append", &format!("(J){SIG_SB_APPEND}"))?,
        sb_append_char: method(env, &sb, "append", &format!("(C){SIG_SB_APPEND}"))?,
        sb_append_bool: method(env, &sb, "append", &format!("(Z){SIG_SB_APPEND}"))?,
        sb_append_double: method(env, &sb, "append", &format!("(D){SIG_SB_APPEND}"))?,
        sb_append_float: method(env, &sb, "append", &format!("(F){SIG_SB_APPEND}"))?,
        sb_append_obj: method(env, &sb, "append", &format!("(Ljava/lang/Object;){SIG_SB_APPEND}"))?,
        sb_ctor: method(env, &sb, "<init>", "()V")?,
        sb_ctor_str: method(env, &sb, "<init>", "(Ljava/lang/String;)V")?,
        sb_to_string: method(env, &sb, "toString", SIG_TO_STRING)?,
        sb_length: method(env, &sb, "length", "()I")?,
        list_size: method(env, &list, "size", "()I")?,
        list_is_empty: method(env, &list, "isEmpty", "()Z")?,
        list_get: method(env, &list, "get", SIG_LIST_GET)?,
        list_add: method(env, &list, "add", SIG_LIST_ADD)?,
        sb: env.new_global_ref(&sb).ok()?,
        list: env.new_global_ref(&list).ok()?,
        string: env.new_global_ref(&string).ok()?,
        string_length: method(env, &string, "length", "()I")?,
        string_char_at: method(env, &string, "charAt", "(I)C")?,
        map: env.new_global_ref(&map).ok()?,
        map_put: method(env, &map, "put", SIG_MAP_PUT)?,
        map_get: method(env, &map, "get", SIG_MAP_GET)?,
        map_size: method(env, &map, "size", "()I")?,
    };
    let _ = env.exception_clear();
    Some(ids)
}

/// `class` 的全名（斜杠分隔）、`factory` 是 `valueOf` 的签名、`name` / `sig` 是拆箱方法。
fn wrapper(env: &mut JNIEnv, class: &str, factory: &str, name: &str, sig: &str) -> Option<Wrapper> {
    let cls = match env.find_class(class) {
        Ok(c) => c,
        Err(_) => {
            let _ = env.exception_clear();
            return None;
        }
    };
    let value_of = match env.get_static_method_id(&cls, "valueOf", factory) {
        Ok(id) => id,
        Err(_) => {
            let _ = env.exception_clear();
            return None;
        }
    };
    let value = match env.get_method_id(&cls, name, sig) {
        Ok(id) => id,
        Err(_) => {
            let _ = env.exception_clear();
            return None;
        }
    };
    let cls = env.new_global_ref(&cls).ok()?;
    Some(Wrapper {
        cls,
        value_of,
        value,
    })
}

fn cache(env: &mut JNIEnv) -> Option<&'static Cache> {
    if let Some(c) = CACHE.get() {
        return Some(c);
    }
    let bridge = match env.find_class(BRIDGE) {
        Ok(c) => c,
        Err(_) => {
            let _ = env.exception_clear();
            return None;
        }
    };
    let bridge = env.new_global_ref(&bridge).ok()?;
    let built = Cache {
        bridge,
        ids: Mutex::new(HashMap::new()),
        boolean: wrapper(env, "java/lang/Boolean", "(Z)Ljava/lang/Boolean;", "booleanValue", "()Z"),
        int: wrapper(env, "java/lang/Integer", "(I)Ljava/lang/Integer;", "intValue", "()I"),
        long: wrapper(env, "java/lang/Long", "(J)Ljava/lang/Long;", "longValue", "()J"),
        double: wrapper(env, "java/lang/Double", "(D)Ljava/lang/Double;", "doubleValue", "()D"),
        float: wrapper(env, "java/lang/Float", "(F)Ljava/lang/Float;", "floatValue", "()F"),
        char: wrapper(env, "java/lang/Character", "(C)Ljava/lang/Character;", "charValue", "()C"),
        byte: wrapper(env, "java/lang/Byte", "(B)Ljava/lang/Byte;", "intValue", "()I"),
        short: wrapper(env, "java/lang/Short", "(S)Ljava/lang/Short;", "intValue", "()I"),
        classes: Mutex::new(HashMap::new()),
        facts: Mutex::new(HashMap::new()),
        ret_fields: OnceLock::new(),
        fast: OnceLock::new(),
    };
    // 并发初始化时只有先到的一份生效，其余线程直接复用。
    let _ = CACHE.set(built);
    CACHE.get()
}

/// 取 JavaBridge 的静态方法 ID（带缓存）。
fn bridge(env: &mut JNIEnv, method: &str, sig: &str) -> Option<(&'static Cache, JStaticMethodID)> {
    let c = cache(env)?;
    if let Ok(ids) = c.ids.lock() {
        if let Some(id) = ids.get(method) {
            return Some((c, *id));
        }
    }
    let id = match env.get_static_method_id(&c.bridge, method, sig) {
        Ok(id) => id,
        Err(_) => {
            // GetStaticMethodID 失败会挂起 NoSuchMethodError，必须清掉
            let _ = env.exception_clear();
            return None;
        }
    };
    if let Ok(mut ids) = c.ids.lock() {
        ids.insert(method.to_string(), id);
    }
    Some((c, id))
}

/// 用缓存的方法 ID 调 JavaBridge 静态方法。
///
/// `JValue` 转 `jvalue` 在栈上完成，参数最多三个，不需要堆分配。
fn call_static_raw<'local>(
    env: &mut JNIEnv<'local>,
    class: &GlobalRef,
    id: JStaticMethodID,
    ret: ReturnType,
    args: &[JValue],
) -> jni::errors::Result<JValueOwned<'local>> {
    let mut buf = [jvalue { j: 0 }; 4];
    if args.len() <= buf.len() {
        for (i, a) in args.iter().enumerate() {
            buf[i] = a.as_jni();
        }
        let raw = &buf[..args.len()];
        unsafe { env.call_static_method_unchecked(class, id, ret, raw) }
    } else {
        let raw: Vec<jvalue> = args.iter().map(|a| a.as_jni()).collect();
        unsafe { env.call_static_method_unchecked(class, id, ret, &raw) }
    }
}

/// 装箱后的基本类型。
#[derive(Clone, Copy)]
enum Boxed {
    Bool,
    Int,
    Long,
    Double,
    Float,
    Char,
    Byte,
    Short,
}

fn wrapper_of(c: &Cache, k: Boxed) -> Option<&Wrapper> {
    match k {
        Boxed::Bool => c.boolean.as_ref(),
        Boxed::Int => c.int.as_ref(),
        Boxed::Long => c.long.as_ref(),
        Boxed::Double => c.double.as_ref(),
        Boxed::Float => c.float.as_ref(),
        Boxed::Char => c.char.as_ref(),
        Boxed::Byte => c.byte.as_ref(),
        Boxed::Short => c.short.as_ref(),
    }
}

fn box_prim<'local>(
    env: &mut JNIEnv<'local>,
    k: Boxed,
    arg: JValue,
) -> Result<JObject<'local>, String> {
    match cache(env).and_then(|c| wrapper_of(c, k)) {
        Some(w) => {
            let raw = [arg.as_jni()];
            // SAFETY: 方法 ID 来自 `wrapper` 的签名查找，实参个数、类型与签名一致。
            let ret = unsafe {
                env.call_static_method_unchecked(&w.cls, w.value_of, ReturnType::Object, &raw)
            }
            .map_err(|e| e.to_string())?;
            Ok(take_obj(ret))
        }
        None => {
            // 缓存没建立起来（极端情况）时退回按名字查找
            let (class, sig) = match k {
                Boxed::Bool => ("java/lang/Boolean", "(Z)Ljava/lang/Boolean;"),
                Boxed::Int => ("java/lang/Integer", "(I)Ljava/lang/Integer;"),
                Boxed::Long => ("java/lang/Long", "(J)Ljava/lang/Long;"),
                Boxed::Double => ("java/lang/Double", "(D)Ljava/lang/Double;"),
                Boxed::Float => ("java/lang/Float", "(F)Ljava/lang/Float;"),
                Boxed::Char => ("java/lang/Character", "(C)Ljava/lang/Character;"),
                Boxed::Byte => ("java/lang/Byte", "(B)Ljava/lang/Byte;"),
                Boxed::Short => ("java/lang/Short", "(S)Ljava/lang/Short;"),
            };
            let cls = env.find_class(class).map_err(|e| e.to_string())?;
            let ret = env
                .call_static_method(&cls, "valueOf", sig, &[arg])
                .map_err(|e| e.to_string())?;
            Ok(match ret {
                JValueOwned::Object(o) => o,
                _ => JObject::null(),
            })
        }
    }
}

/// 用缓存的 ID 调包装类的拆箱方法。
fn unbox<'local>(
    env: &mut JNIEnv<'local>,
    obj: &JObject,
    pick: fn(&Cache) -> Option<&Wrapper>,
    ret: ReturnType,
) -> Option<JValueOwned<'local>> {
    let w = cache(env).and_then(pick)?;
    unsafe { env.call_method_unchecked(obj, w.value, ret, &[]) }.ok()
}

thread_local! {
    /// `to_java` 的当前嵌套深度（按线程计）。自引用的脚本数组（`a[0] = a`）转成
    /// Java 数组时会无限递归直到栈溢出、带走整个进程，所以用上限把它变成普通错误。
    static TO_JAVA_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// `from_java` 的当前嵌套深度（按线程计）。宿主把自引用的 Java 数组交给脚本时，
    /// 不设上限会一路递归到 Java 栈溢出（实测得到 `StackOverflowError`）。
    static FROM_JAVA_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 递归深度上限；退出作用域时自动减一，函数提前 return 也不会漏减。
struct FromJavaDepth;

impl Drop for FromJavaDepth {
    fn drop(&mut self) {
        FROM_JAVA_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// 递归深度上限；退出作用域时自动减一，函数提前 return 也不会漏减。
struct ToJavaDepth;

impl Drop for ToJavaDepth {
    fn drop(&mut self) {
        TO_JAVA_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// 把解释器的值装箱成一个 Java 对象（用于 Object[] 实参）。
pub fn to_java<'local>(env: &mut JNIEnv<'local>, v: &Value) -> Result<JObject<'local>, String> {
    let depth = TO_JAVA_DEPTH.with(|d| {
        let n = d.get() + 1;
        d.set(n);
        n
    });
    // 守卫必须先于上限检查创建：超限走的也是本函数的 return，否则这次
    // 递归累加的深度永远不会减回去，该线程之后的实参转换会一直报同一个错。
    let _guard = ToJavaDepth;
    if depth > 64 {
        return Err("array nesting too deep or self-referencing array".to_string());
    }
    match v {
        Value::Null => Ok(JObject::null()),
        Value::Bool(b) => box_prim(env, Boxed::Bool, JValue::Bool(*b as u8)),
        Value::Byte(i) => box_prim(env, Boxed::Byte, JValue::Byte(*i as i8)),
        Value::Short(i) => box_prim(env, Boxed::Short, JValue::Short(*i as i16)),
        Value::Int(i) => {
            if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 {
                box_prim(env, Boxed::Int, JValue::Int(*i as i32))
            } else {
                box_prim(env, Boxed::Long, JValue::Long(*i))
            }
        }
        Value::Long(i) => box_prim(env, Boxed::Long, JValue::Long(*i)),
        Value::Float(f) => box_prim(env, Boxed::Double, JValue::Double(*f)),
        Value::Float32(f) => box_prim(env, Boxed::Float, JValue::Float(*f)),
        Value::Str(s) => {
            let js = new_string(env, s)?;
            Ok(js.into())
        }
        Value::Char(c) => box_prim(env, Boxed::Char, JValue::Char(*c)),
        // 值离开 Rust 交给 Java：代理一旦传出去就可能被 Java 长期持有并回调。
        Value::Obj(g) => {
            pin_proxy(v);
            g.load_res(env)
        }
        // 脚本 lambda 转成 Java 侧标记对象，由 JavaBridge 在需要时生成接口代理
        Value::Lambda(c) => {
            // 只带走 id 标记的闭包必须由会话强引用：Java 稍后（可能在别的线程）
            // 按 id 回调时，闭包不能已随 Value 释放。
            crate::interp::register_lambda_current(c.clone());
            lambda_handle(env, current_session(), c.id)
        }
        // 方法引用同样转成标记对象，用负 id 区分
        Value::MethodRef(target, name) => {
            let id = register_method_ref(env, (**target).clone(), name.clone());
            lambda_handle(env, current_session(), id)
        }
        // Class 字面量尽量还原成真实的 java.lang.Class，避免 Java 侧收到 null
        // （如 Array.newInstance(int.class, n) 内部会调用 componentType.isPrimitive()）。
        // 脚本内部类型没有对应实体，各类占位符也不是真实 Class，仍返回 null。
        Value::ClassRef(name) => {
            // `@method:` / `@field:` / `@ctor:` / `@anno:` 都是脚本侧占位符，
            // 没有对应的实体 Class。直接返回 null，避免走 resolveClass 把
            // ClassNotFoundException 记进 LAST_THROWABLE（污染后续 catch 绑定）。
            if name.starts_with('@') {
                return Ok(JObject::null());
            }
            Ok(match class_object_inner(env, name) {
                Ok(Value::Obj(g)) => g.load_res(env)?,
                _ => JObject::null(),
            })
        }
        // 脚本实例转成 Java 侧标记对象，从 Java 容器取回时能还原成原实例。
        // 匿名继承 Java 类的实例本身就是一个真实的 Java 对象，必须直接返回它，
        // 否则 `registerReceiver(this, ...)` 之类的调用会拿到脚本标记对象。
        Value::ScriptObj(rc) => {
            if let Some(h) = rc.borrow().java_handle.clone() {
                return Ok(global_obj(&h));
            }
            let id = register_script_obj(rc);
            script_handle(env, id)
        }
        Value::Array(items) => {
            let elem = items.elem_type();
            let items = items.borrow();
            let n = items.len() as i32;
            // 基本类型数组按组件类型生成真实数组：`byte[]` 若退化成 Object[]，
            // `InputStream.read` / `BitmapFactory.decodeByteArray` 等都无法匹配。
            let prim = elem.as_deref().map(|e| e.rsplit('.').next().unwrap_or(e));
            match prim {
                Some("byte") => {
                    let vals: Vec<i8> = items
                        .iter()
                        .map(|v| array_elem_i64(v, "byte").map(|i| i as i8))
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_byte_array(n).map_err(|e| e.to_string())?;
                    env.set_byte_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("short") => {
                    let vals: Vec<i16> = items
                        .iter()
                        .map(|v| array_elem_i64(v, "short").map(|i| i as i16))
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_short_array(n).map_err(|e| e.to_string())?;
                    env.set_short_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("int") => {
                    let vals: Vec<i32> = items
                        .iter()
                        .map(|v| array_elem_i64(v, "int").map(|i| i as i32))
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_int_array(n).map_err(|e| e.to_string())?;
                    env.set_int_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("long") => {
                    let vals: Vec<i64> = items
                        .iter()
                        .map(|v| array_elem_i64(v, "long"))
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_long_array(n).map_err(|e| e.to_string())?;
                    env.set_long_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("float") => {
                    let vals: Vec<f32> = items
                        .iter()
                        .map(|v| array_elem_f64(v, "float").map(|f| f as f32))
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_float_array(n).map_err(|e| e.to_string())?;
                    env.set_float_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("double") => {
                    let vals: Vec<f64> = items
                        .iter()
                        .map(|v| array_elem_f64(v, "double"))
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_double_array(n).map_err(|e| e.to_string())?;
                    env.set_double_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("boolean") => {
                    let vals: Vec<u8> = items
                        .iter()
                        .map(|v| match v {
                            Value::Bool(b) => Ok(*b as u8),
                            other => array_elem_i64(other, "boolean").map(|i| (i != 0) as u8),
                        })
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_boolean_array(n).map_err(|e| e.to_string())?;
                    env.set_boolean_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("char") => {
                    let vals: Vec<u16> = items
                        .iter()
                        .map(|v| match v {
                            Value::Char(c) => Ok(*c),
                            other => array_elem_i64(other, "char").map(|i| i as u16),
                        })
                        .collect::<Result<_, _>>()?;
                    let arr = env.new_char_array(n).map_err(|e| e.to_string())?;
                    env.set_char_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                _ => {
                    // 组件类型能解析成 Java 类就按它建真实数组：
                    // `int[][]` 必须是 `[[I`，退化成 `Object[]` 会让 `f(int[][])` 的反射匹配失败。
                    let elem_class = elem.as_deref().filter(|e| is_class(env, e));
                    let arr = match elem_class {
                        Some(name) => match class_object_inner(env, name) {
                            Ok(Value::Obj(g)) => {
                                let cls: JClass = g.load_res(env)?.into();
                                env.new_object_array(n, &cls, JObject::null())
                            }
                            _ => env.new_object_array(n, "java/lang/Object", JObject::null()),
                        },
                        None => env.new_object_array(n, "java/lang/Object", JObject::null()),
                    }
                    .map_err(|e| e.to_string())?;
                    // 每个 to_java 都会产生局部引用（装箱对象、字符串），元素超过
                    // ART 局部引用表上限（512）会直接 abort。按 CHUNK 分帧：
                    // 已写入数组的元素由数组自身持有，出帧后依然有效。
                    const CHUNK: usize = 256;
                    let mut done = 0usize;
                    while done < items.len() {
                        let end = (done + CHUNK).min(items.len());
                        let base = done;
                        let slice = &items[done..end];
                        scoped(env, CHUNK as i32 + 8, |e| {
                            for (k, item) in slice.iter().enumerate() {
                                let obj = to_java(e, item)?;
                                e.set_object_array_element(&arr, (base + k) as i32, &obj)
                                    .map_err(|err| err.to_string())?;
                            }
                            Ok(())
                        })?;
                        done = end;
                    }
                    Ok(arr.into())
                }
            }
        }
    }
}

/// 基本类型数组元素转换：数值 / char / boolean 之间按脚本语义互转，
/// 其余类型（String、null、对象等）直接报错——不能像 `num_i64` 那样静默变成 0，
/// 否则 `new int[] { "x" }` 会悄悄得到一个 0 元素。
fn array_elem_i64(v: &Value, ty: &str) -> Result<i64, String> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Ok(*i),
        Value::Float32(f) => Ok(*f as i64),
        Value::Float(f) => Ok(*f as i64),
        Value::Char(c) => Ok(*c as i64),
        Value::Bool(b) => Ok(*b as i64),
        other => Err(format!("cannot convert {} to {ty}", value_kind(other))),
    }
}

fn array_elem_f64(v: &Value, ty: &str) -> Result<f64, String> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Ok(*i as f64),
        Value::Float32(f) => Ok(*f as f64),
        Value::Float(f) => Ok(*f),
        Value::Char(c) => Ok(*c as f64),
        Value::Bool(b) => Ok(*b as i64 as f64),
        other => Err(format!("cannot convert {} to {ty}", value_kind(other))),
    }
}

/// 错误消息用的类型名，与 `interp::type_name` 保持一致。
fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Int(_) => "int",
        Value::Byte(_) => "byte",
        Value::Short(_) => "short",
        Value::Long(_) => "long",
        Value::Float(_) => "double",
        Value::Float32(_) => "float",
        Value::Str(_) => "String",
        Value::Char(_) => "char",
        Value::Obj(_) => "Object",
        Value::Array(_) => "array",
        Value::ScriptObj(_) => "Object",
        Value::ClassRef(_) => "Class",
        Value::Lambda(_) | Value::MethodRef(_, _) => "function",
    }
}

fn num_i64(v: &Value) -> i64 {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => *i,
        Value::Float32(f) => *f as i64,
        Value::Float(f) => *f as i64,
        Value::Char(c) => *c as i64,
        Value::Bool(b) => *b as i64,
        _ => 0,
    }
}

fn num_f64(v: &Value) -> f64 {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => *i as f64,
        Value::Float32(f) => *f as f64,
        Value::Float(f) => *f,
        Value::Char(c) => *c as f64,
        Value::Bool(b) => *b as i64 as f64,
        _ => 0.0,
    }
}

fn args_array<'local>(
    env: &mut JNIEnv<'local>,
    args: &[Value],
) -> Result<JObject<'local>, String> {
    let arr = env
        .new_object_array(args.len() as i32, "java/lang/Object", JObject::null())
        .map_err(|e| e.to_string())?;
    for (i, a) in args.iter().enumerate() {
        let obj = to_java(env, a)?;
        env.set_object_array_element(&arr, i as i32, &obj)
            .map_err(|e| e.to_string())?;
    }
    Ok(arr.into())
}

fn call_bridge<'local, 'a>(
    env: &mut JNIEnv<'local>,
    method: &str,
    sig: &str,
    args: &[JValue],
    ctx: impl Into<Ctx<'a>>,
) -> Result<JObject<'local>, String> {
    let ctx = ctx.into();
    let Some((c, id)) = bridge(env, method, sig) else {
        return Err(format!("{ctx}: JavaBridge.{method} not found"));
    };
    match call_static_raw(env, &c.bridge, id, ReturnType::Object, args) {
        Ok(v) => {
            if let Some(msg) = take_exception(env, ctx) {
                return Err(msg);
            }
            Ok(take_obj(v))
        }
        Err(e) => {
            if let Some(msg) = take_exception(env, ctx) {
                return Err(msg);
            }
            Err(format!("{ctx}: {e}"))
        }
    }
}

/// 调用返回 `boolean` 的 bridge 静态方法。
///
/// 走 `bridge()` 的类引用/方法 ID 缓存：`is_class`、`has_static_method` 在
/// 静态调用判定里每次都要查一遍，早先每次都 `FindClass` 一次 JavaBridge。
fn call_bridge_bool<'a>(
    env: &mut JNIEnv,
    method: &str,
    sig: &str,
    args: &[JValue],
    ctx: impl Into<Ctx<'a>>,
) -> Result<bool, String> {
    let ctx = ctx.into();
    let Some((c, id)) = bridge(env, method, sig) else {
        return Err(format!("{ctx}: JavaBridge.{method} not found"));
    };
    let r = call_static_raw(
        env,
        &c.bridge,
        id,
        ReturnType::Primitive(Primitive::Boolean),
        args,
    );
    let _ = take_exception_quiet(env, ctx);
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
}

/// `JavaBridge.typeTag` 的返回值，必须与 Kotlin 侧 `TAG_*` 常量一致。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Null,
    Array,
    Str,
    Int,
    Long,
    Double,
    Float,
    Bool,
    Char,
    Byte,
    Short,
    Script,
    Lambda,
    Other,
}

/// 调用返回 `int` 的 bridge 静态方法。
fn call_bridge_int(
    env: &mut JNIEnv,
    method: &str,
    sig: &str,
    args: &[JValue],
) -> Result<i32, String> {
    let Some((c, id)) = bridge(env, method, sig) else {
        return Err(format!("{method}: JavaBridge.{method} not found"));
    };
    match call_static_raw(
        env,
        &c.bridge,
        id,
        ReturnType::Primitive(Primitive::Int),
        args,
    ) {
        Ok(JValueOwned::Int(i)) => Ok(i),
        Ok(_) => Err(format!("{method} did not return an int")),
        Err(e) => {
            if let Some(msg) = take_exception_quiet(env, method) {
                return Err(msg);
            }
            Err(format!("{method}: {e}"))
        }
    }
}

/// 一次调用拿到 Java 返回值的分类，替代原来最多 8 次 `IsInstanceOf`。
/// 失败时按普通对象处理，保持与旧实现一致的宽松语义。
fn object_kind(env: &mut JNIEnv, obj: &JObject) -> Kind {
    match call_bridge_int(env, "typeTag", SIG_TYPE_TAG, &[JValue::Object(obj)]) {
        Ok(t) => kind_from_tag(t),
        // 失败时按普通对象处理，保持与旧实现一致的宽松语义。
        Err(_) => Kind::Other,
    }
}

fn kind_from_tag(t: i32) -> Kind {
    match t {
        1 => Kind::Array,
        2 => Kind::Str,
        3 => Kind::Int,
        4 => Kind::Long,
        // Byte / Short 要各自用本类的 intValue，不能共用 Integer 的 ID
        11 => Kind::Byte,
        12 => Kind::Short,
        5 => Kind::Double,
        6 => Kind::Float,
        7 => Kind::Bool,
        8 => Kind::Char,
        9 => Kind::Script,
        13 => Kind::Lambda,
        0 => Kind::Null,
        _ => Kind::Other,
    }
}

/// 调用返回 `RetHolder` 的 bridge 方法（Kotlin 已顺手算好返回值分类），
/// 一次取回 `(分类, 值)`，省掉 `typeTag` 那次 JNI 往返。
fn call_bridge_ret<'local, 'a>(
    env: &mut JNIEnv<'local>,
    method: &str,
    sig: &str,
    args: &[JValue],
    ctx: impl Into<Ctx<'a>>,
) -> Result<(Kind, JObject<'local>), String> {
    let holder = call_bridge(env, method, sig, args, ctx)?;
    // 必须在后续任何桥接调用之前读：容器按线程复用，下次调用会覆盖。
    // 读不到就不能把 holder 本体当返回值交给脚本：那是个静默的错误值。
    let Some(ids) = ret_fields(env, &holder) else {
        return Err("RetHolder: tag/value fields not found".to_string());
    };
    let tag = env.get_field_unchecked(&holder, &ids.0, INT);
    let value = env.get_field_unchecked(&holder, &ids.1, ReturnType::Object);
    match (tag, value) {
        (Ok(JValueOwned::Int(t)), Ok(JValueOwned::Object(value))) => {
            Ok((kind_from_tag(t), JObject::from(value)))
        }
        (tag, value) => {
            let _ = env.exception_clear();
            Err(format!(
                "RetHolder: failed to read tag/value ({tag:?}, {value:?})"
            ))
        }
    }
}

/// `RetHolder.tag` / `RetHolder.value` 的字段 ID，首次取到后缓存。
fn ret_fields(env: &mut JNIEnv, holder: &JObject) -> Option<(JFieldID, JFieldID)> {
    let c = cache(env)?;
    if let Some(ids) = c.ret_fields.get() {
        return Some(*ids);
    }
    let cls = match env.get_object_class(holder) {
        Ok(cls) => cls,
        Err(_) => {
            let _ = env.exception_clear();
            return None;
        }
    };
    let (tag, value) = match (
        env.get_field_id(&cls, "tag", "I"),
        env.get_field_id(&cls, "value", "Ljava/lang/Object;"),
    ) {
        (Ok(tag), Ok(value)) => (tag, value),
        _ => {
            let _ = env.exception_clear();
            return None;
        }
    };
    let _ = c.ret_fields.set((tag, value));
    c.ret_fields.get().copied()
}

/// 创建 Java 侧的 lambda 标记对象（LambdaHandle）。
pub fn lambda_handle<'local>(
    env: &mut JNIEnv<'local>,
    session: i64,
    id: i64,
) -> Result<JObject<'local>, String> {
    call_bridge(
        env,
        "lambdaHandle",
        "(JJ)Ljava/lang/Object;",
        &[JValue::Long(session), JValue::Long(id)],
        "create lambda proxy",
    )
}

/// 创建 Java 侧的脚本实例标记对象（ScriptHandle）。
fn script_handle<'local>(env: &mut JNIEnv<'local>, id: i64) -> Result<JObject<'local>, String> {
    call_bridge(
        env,
        "scriptHandle",
        "(JJ)Ljava/lang/Object;",
        &[JValue::Long(current_session()), JValue::Long(id)],
        "create script object handle",
    )
}

/// 把脚本对象包装成指定 Java 接口的代理（顶层 `this.getInterface` 使用）。
pub fn script_proxy<'local>(
    env: &mut JNIEnv<'local>,
    id: i64,
    class_name: &str,
) -> Result<JObject<'local>, String> {
    let name = new_string(env, class_name)?;
    call_bridge(
        env,
        "scriptProxy",
        "(JJLjava/lang/String;)Ljava/lang/Object;",
        &[
            JValue::Long(current_session()),
            JValue::Long(id),
            JValue::Object(&name),
        ],
        "create script interface proxy",
    )
}

/// 用真实 `Class` 对象包装脚本对象（顶层 `this.getInterface(SomeClass.class)`）。
///
/// 与按类名解析的区别：Class 自带它的 ClassLoader，插件 dex 里的接口也能建代理。
pub fn script_proxy_for_class<'local>(
    env: &mut JNIEnv<'local>,
    id: i64,
    class: &JObject<'local>,
) -> Result<JObject<'local>, String> {
    call_bridge(
        env,
        "scriptProxyForClass",
        "(JJLjava/lang/Class;)Ljava/lang/Object;",
        &[
            JValue::Long(current_session()),
            JValue::Long(id),
            JValue::Object(class),
        ],
        "create script interface proxy",
    )
}

/// 把 Java 返回值归一化为解释器的值。
pub fn from_java(env: &mut JNIEnv, obj: JObject) -> Result<Value, String> {
    scoped(env, 16, |env| from_java_inner(env, obj))
}

/// 读出 Java 数组的组件类型名（`Class.getComponentType().getName()`）。
/// 基本类型得到 `byte`/`int` 这类名字，数组组件得到 `[B`、`[Ljava.lang.String;`。
fn array_component_name(env: &mut JNIEnv, arr: &JObject) -> Option<String> {
    let cls = env.get_object_class(arr).ok()?;
    let comp = env
        .call_method(&cls, "getComponentType", "()Ljava/lang/Class;", &[])
        .ok()?
        .l()
        .ok()?;
    if comp.is_null() {
        return None;
    }
    let name = env
        .call_method(&comp, "getName", "()Ljava/lang/String;", &[])
        .ok()?
        .l()
        .ok()?;
    let js: JString = name.into();
    env.get_string(&js)
        .ok()
        .map(|s| class_name_to_elem(&s.to_string_lossy()))
}

/// JVM 类名转成解释器的组件类型写法：`[B` → `byte[]`，`java.lang.String` 原样保留。
fn class_name_to_elem(name: &str) -> String {
    if let Some(rest) = name.strip_prefix('[') {
        let prim = match rest.chars().next() {
            Some('B') => Some("byte"),
            Some('C') => Some("char"),
            Some('S') => Some("short"),
            Some('I') => Some("int"),
            Some('J') => Some("long"),
            Some('F') => Some("float"),
            Some('D') => Some("double"),
            Some('Z') => Some("boolean"),
            _ => None,
        };
        if let Some(p) = prim {
            return format!("{p}[]");
        }
        // 多维数组：`[[I` 的元素类型本身还是数组（`[I`），要递归剥一层，
        // 否则原样返回后在 Kotlin 侧找不到类，退化成 `Object[]`。
        if let Some(inner) = rest.strip_prefix('[') {
            return format!("{}[]", class_name_to_elem(inner));
        }
        if let Some(obj) = rest.strip_prefix('L') {
            return format!("{}[]", obj.trim_end_matches(';').replace('/', "."));
        }
        return name.to_string();
    }
    name.replace('/', ".")
}

/// 基本类型数组整块读出（一次 JNI region 拷贝），避免逐元素装箱。
///
/// 逐元素路径要为每个元素分配一个包装对象并多次往返 JNI，
/// 几十 KB 的 `byte[]`（图片数据）会把会话闸门占死。
/// 返回 None 表示不是基本类型数组，交给 `boxArray` 的通用路径。
fn prim_array_elems(env: &mut JNIEnv, obj: &JObject, comp: &str) -> Option<Vec<Value>> {
    match comp {
        "byte" => {
            let arr = unsafe { JByteArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0i8; len];
            env.get_byte_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(|v| Value::Byte(v as i64)).collect())
        }
        "short" => {
            let arr = unsafe { JShortArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0i16; len];
            env.get_short_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(|v| Value::Short(v as i64)).collect())
        }
        "int" => {
            let arr = unsafe { JIntArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0i32; len];
            env.get_int_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(|v| Value::Int(v as i64)).collect())
        }
        "long" => {
            let arr = unsafe { JLongArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0i64; len];
            env.get_long_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(Value::Long).collect())
        }
        "float" => {
            let arr = unsafe { JFloatArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0f32; len];
            env.get_float_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(Value::Float32).collect())
        }
        "double" => {
            let arr = unsafe { JDoubleArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0f64; len];
            env.get_double_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(Value::Float).collect())
        }
        "boolean" => {
            let arr = unsafe { JBooleanArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0u8; len];
            env.get_boolean_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(|v| Value::Bool(v != 0)).collect())
        }
        "char" => {
            let arr = unsafe { JCharArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0u16; len];
            env.get_char_array_region(&arr, 0, &mut buf).ok()?;
            // Java char 是 16 位，代理项原样保留，不再因为转不成 Rust char 而放弃。
            Some(buf.into_iter().map(Value::Char).collect())
        }
        _ => None,
    }
}

/// 把 Java 侧的基本类型array write-back进脚本数组，直接覆盖原有槽位。
///
/// 只读一次 region、从第一个差异处开始覆盖：既省掉「先比对再重建」的二次读取，
/// 也不再为几十 KB 的数组重新分配几十万个 `Value`（每张图就是几 MB 的 GC 压力）。
/// 返回 true 表示已处理（含内容无变化），false 表示不是基本类型数组。
fn prim_array_sync(env: &mut JNIEnv, obj: &JObject, comp: &str, items: &mut Vec<Value>) -> bool {
    macro_rules! sync {
        ($ty:ty, $jarr:ty, $region:ident, $conv:expr, $val:expr) => {{
            let arr = unsafe { <$jarr>::from_raw(obj.as_raw()) };
            let len = match env.get_array_length(&arr) {
                Ok(len) => len as usize,
                // 类型对不上就交回 boxArray 兜底，别把数组丢着不同步
                Err(_) => return false,
            };
            let mut buf = vec![0 as $ty; len];
            if env.$region(&arr, 0, &mut buf).is_err() {
                return false;
            }
            let conv: fn(&Value) -> $ty = $conv;
            let n = items.len().min(buf.len());
            let mut at = 0;
            while at < n && conv(&items[at]) == buf[at] {
                at += 1;
            }
            for j in at..n {
                items[j] = $val(buf[j]);
            }
            true
        }};
    }
    match comp {
        "byte" => sync!(
            i8,
            JByteArray,
            get_byte_array_region,
            |v: &Value| num_i64(v) as i8,
            |b: i8| Value::Byte(b as i64)
        ),
        "short" => sync!(
            i16,
            JShortArray,
            get_short_array_region,
            |v: &Value| num_i64(v) as i16,
            |b: i16| Value::Short(b as i64)
        ),
        "int" => sync!(
            i32,
            JIntArray,
            get_int_array_region,
            |v: &Value| num_i64(v) as i32,
            |b: i32| Value::Int(b as i64)
        ),
        "long" => sync!(
            i64,
            JLongArray,
            get_long_array_region,
            num_i64,
            Value::Long
        ),
        "float" => sync!(
            f32,
            JFloatArray,
            get_float_array_region,
            |v: &Value| num_f64(v) as f32,
            Value::Float32
        ),
        "double" => sync!(
            f64,
            JDoubleArray,
            get_double_array_region,
            num_f64,
            Value::Float
        ),
        "boolean" => sync!(
            u8,
            JBooleanArray,
            get_boolean_array_region,
            bool_u8,
            |b: u8| Value::Bool(b != 0)
        ),
        "char" => {
            let arr = unsafe { JCharArray::from_raw(obj.as_raw()) };
            let len = match env.get_array_length(&arr) {
                Ok(len) => len as usize,
                Err(_) => return false,
            };
            let mut buf = vec![0u16; len];
            if env.get_char_array_region(&arr, 0, &mut buf).is_err() {
                return false;
            }
            let n = items.len().min(buf.len());
            let mut at = 0;
            while at < n && char_u16(&items[at]) == buf[at] {
                at += 1;
            }
            for j in at..n {
                items[j] = Value::Char(buf[j]);
            }
            true
        }
        _ => false,
    }
}

/// 基本类型名（`byte`/`int`…），用于免去每次调用都问一次 Java 组件类型。
fn prim_elem_name(elem: &Option<String>) -> Option<String> {
    let e = elem.as_deref()?;
    match e {
        "byte" | "short" | "int" | "long" | "float" | "double" | "boolean" | "char" => {
            Some(e.to_string())
        }
        _ => None,
    }
}

fn bool_u8(v: &Value) -> u8 {
    match v {
        Value::Bool(b) => *b as u8,
        other => (num_i64(other) != 0) as u8,
    }
}

fn char_u16(v: &Value) -> u16 {
    match v {
        Value::Char(c) => *c as u16,
        other => num_i64(other) as u16,
    }
}

fn from_java_inner(env: &mut JNIEnv, obj: JObject) -> Result<Value, String> {
    if obj.is_null() {
        return Ok(Value::Null);
    }
    let kind = object_kind(env, &obj);
    from_java_kind(env, kind, obj)
}

/// 按已知的返回值分类转换；`kind` 由 Kotlin 侧随返回值一并给出，或来自 `typeTag`。
fn from_java_kind(env: &mut JNIEnv, kind: Kind, obj: JObject) -> Result<Value, String> {
    let _depth_guard = FromJavaDepth;
    let depth = FROM_JAVA_DEPTH.with(|d| {
        let n = d.get() + 1;
        d.set(n);
        n
    });
    if depth > 64 {
        return Err("array nesting too deep or self-referencing array".to_string());
    }
    match kind {
        Kind::Null => Ok(Value::Null),
        // Java 数组（含基本类型数组）先由 bridge 装箱成 Object[]，再逐元素递归转换
        Kind::Array => {
            // 组件类型先于装箱读出：`byte[]` 装箱后元素变成 Integer，
            // 靠值推断只会得到 int[]，回传时无法匹配 byte[] 形参。
            let comp = array_component_name(env, &obj);
            // 基本类型数组整块拷贝：逐元素装箱要几万次 JNI 往返，
            // 图片这类几十 KB 的 byte[] 会把会话闸门长时间占死。
            if let Some(name) = comp.as_deref() {
                // 大的基本类型数组不展开：几十 KB 的图片数据展开后是 32 字节一个元素，
                // 复制和内存都跟着涨。保持为 Java 数组本身，按下标逐个读写。
                let prim = !name.ends_with("[]");
                let big = raw_array_len(env, &obj).is_some_and(|n| n > LAZY_PRIM_ARRAY_ELEMS);
                if prim && big {
                    return as_object(env, &obj);
                }
                if let Some(vals) = prim_array_elems(env, &obj, name) {
                    let arr_val = ArrayVal::new(vals);
                    arr_val.set_elem(name);
                    return Ok(Value::Array(arr_val));
                }
            }
            let arr = call_bridge(
                env,
                "boxArray",
                SIG_BOX_ARRAY,
                &[JValue::Object(&obj)],
                "array conversion",
            )?;
            if arr.is_null() {
                return as_object(env, &obj);
            }
            let arr = unsafe { JObjectArray::from_raw(arr.as_raw()) };
            let len = env.get_array_length(&arr).map_err(|e| e.to_string())?;
            // 每个 get_object_array_element + 递归转换都会留下局部引用，元素几十万时
            // 会一直累积到整段脚本结束（GC 扫描变慢，引用表紧张时直接失败）。
            // 分批开帧，每帧只转换 CHUNK 个元素；转换结果里持有的是 GlobalRef 或
            // 纯 Rust 值，出帧后依然有效。
            const CHUNK: usize = 256;
            let mut items = Vec::with_capacity(len as usize);
            let mut start = 0usize;
            while start < len as usize {
                let end = (start + CHUNK).min(len as usize);
                let part = scoped(env, CHUNK as i32 + 8, |e| {
                    let mut part = Vec::with_capacity(end - start);
                    for i in start..end {
                        let el = e
                            .get_object_array_element(&arr, i as i32)
                            .map_err(|err| err.to_string())?;
                        part.push(from_java_inner(e, el)?);
                    }
                    Ok(part)
                })?;
                items.extend(part);
                start = end;
            }
            let arr_val = ArrayVal::new(items);
            if let Some(elem) = comp.or_else(|| infer_elem(&arr_val.borrow())) {
                arr_val.set_elem(&elem);
            }
            Ok(Value::Array(arr_val))
        }
        Kind::Str => {
            let js: JString = obj.into();
            Ok(Value::Str(get_string(env, &js)?.into()))
        }
        Kind::Int => match unbox(env, &obj, |c| c.int.as_ref(), INT) {
            Some(JValueOwned::Int(i)) => Ok(Value::Int(i as i64)),
            _ => as_object(env, &obj),
        },
        Kind::Byte => match unbox(env, &obj, |c| c.byte.as_ref(), INT) {
            Some(JValueOwned::Int(i)) => Ok(Value::Byte(i as i8 as i64)),
            _ => as_object(env, &obj),
        },
        Kind::Short => match unbox(env, &obj, |c| c.short.as_ref(), INT) {
            Some(JValueOwned::Int(i)) => Ok(Value::Short(i as i16 as i64)),
            _ => as_object(env, &obj),
        },
        Kind::Long => match unbox(env, &obj, |c| c.long.as_ref(), ReturnType::Primitive(Primitive::Long)) {
            Some(JValueOwned::Long(l)) => Ok(Value::Long(l)),
            _ => as_object(env, &obj),
        },
        Kind::Double => match unbox(env, &obj, |c| c.double.as_ref(), ReturnType::Primitive(Primitive::Double)) {
            Some(JValueOwned::Double(d)) => Ok(Value::Float(d)),
            _ => as_object(env, &obj),
        },
        Kind::Float => match unbox(env, &obj, |c| c.float.as_ref(), ReturnType::Primitive(Primitive::Float)) {
            Some(JValueOwned::Float(f)) => Ok(Value::Float32(f)),
            _ => as_object(env, &obj),
        },
        Kind::Bool => match unbox(env, &obj, |c| c.boolean.as_ref(), ReturnType::Primitive(Primitive::Boolean)) {
            Some(JValueOwned::Bool(b)) => Ok(Value::Bool(b != 0)),
            _ => as_object(env, &obj),
        },
        Kind::Char => match unbox(env, &obj, |c| c.char.as_ref(), ReturnType::Primitive(Primitive::Char)) {
            // Character 里的代理项也是合法的 char，直接按 u16 取回。
            Some(JValueOwned::Char(c)) => Ok(Value::Char(c)),
            _ => as_object(env, &obj),
        },
        // 脚本实例标记对象：还原成注册表中的原实例
        Kind::Script => {
            if let Ok(JValueOwned::Long(id)) = env.get_field(&obj, "id", "J") {
                if let Some(script) = script_obj_by_id(id) {
                    return Ok(script);
                }
            }
            as_object(env, &obj)
        }
        // lambda / 方法引用标记对象：尽量还原成原闭包，保证 `f == g`、`.name` 等语义。
        // 闭包已不在会话的 lambda 表里（跨 eval）时退回普通 Java 对象。
        Kind::Lambda => {
            let f = env.get_field(&obj, "id", "J");
            if let Ok(JValueOwned::Long(id)) = f {
                if let Some(v) = crate::interp::lambda_value_by_id(id) {
                    return Ok(v);
                }
            }
            as_object(env, &obj)
        }
        Kind::Other => as_object(env, &obj),
    }
}

fn as_object(env: &mut JNIEnv, obj: &JObject) -> Result<Value, String> {
    ObjRef::from_local(env, obj).map(Value::Obj)
}

pub fn new_instance(env: &mut JNIEnv, class: &str, args: &[Value]) -> Result<Value, String> {
    scoped(env, 16, |env| new_instance_inner(env, class, args))
}

fn new_instance_inner(env: &mut JNIEnv, class: &str, args: &[Value]) -> Result<Value, String> {
    // `new StringBuilder()` / `new StringBuilder("x")`：直接走缓存的构造器 ID。
    if class == "java.lang.StringBuilder" && args.len() <= 1 {
        if let Some(f) = fast_ids(env) {
            let made: jni::errors::Result<Option<JObject>> = match args {
                // 容量等其它构造形态不在快路径内，交给反射路径。
                [] => unsafe { env.new_object_unchecked(&f.sb, f.sb_ctor, &[]) }.map(Some),
                [Value::Str(s)] => {
                    let js = new_string(env, s)?;
                    let raw = [JValue::Object(&js).as_jni()];
                    unsafe { env.new_object_unchecked(&f.sb, f.sb_ctor_str, &raw) }.map(Some)
                }
                _ => Ok(None),
            };
            let made = match made {
                Ok(m) => m,
                Err(e) => {
                    return Err(take_exception(env, Ctx::Pair("new ", class))
                        .unwrap_or_else(|| format!("new {class}: {e}")))
                }
            };
            if let Some(o) = made {
                return as_object(env, &o);
            }
        }
    }
    let name = new_string(env, class)?;
    let arr = args_array(env, args)?;
    let (kind, ret) = call_bridge_ret(
        env,
        "newInstanceRet",
        SIG_NEW_RET,
        &[JValue::Object(&name), JValue::Object(&arr)],
        Ctx::Pair("new ", class),
    )?;
    from_java_kind(env, kind, ret)
}

/// 已知会原地修改引用类型数组实参的方法名。其它方法调用后不再回读对象数组（见 [`sync_args_back`]）。
const MUTATES_OBJECT_ARRAY: &[&str] = &[
    "sort",
    "parallelSort",
    "fill",
    "shuffle",
    "swap",
    "reverse",
    "arraycopy",
    // `Collection.toArray(T[] a)`：数组够大时结果写在这个数组里
    "toArray",
];

/// 回写时每批读取的元素数：每批开一层局部引用帧，用完即弹。
const SYNC_BATCH: i32 = 256;

/// Java 侧可能原地修改传入的数组（如 `SecureRandom.nextBytes`），
/// 调用结束后把实参数组里的元素同步回脚本数组。
///
/// 基本类型数组每次都回读（一次 region 读 + 逐字节比较，没改动时不产生任何新值）。
/// 引用类型数组的回读要走 `boxArray`（逐元素装箱，再逐个转成脚本值），开销与长度成正比，
/// 而绝大多数调用（`String.format`、`getMessage(new Object[]{..})` 等）并不会改动数组，
/// 所以只在方法名属于 [`MUTATES_OBJECT_ARRAY`] 时才回读。
///
/// 失败时返回错误而不是静默跳过：脚本继续拿旧数据执行，问题只会更难查。
fn sync_args_back(env: &mut JNIEnv, args_obj: &JObject, args: &[Value], method: &str) -> Result<(), String> {
    if !args.iter().any(|a| matches!(a, Value::Array(_))) {
        return Ok(());
    }
    let may_mutate_objects = MUTATES_OBJECT_ARRAY.contains(&method);
    let arr = unsafe { JObjectArray::from_raw(args_obj.as_raw()) };
    for (i, a) in args.iter().enumerate() {
        let Value::Array(items) = a else { continue };
        let Ok(el) = env.get_object_array_element(&arr, i as i32) else {
            continue;
        };
        if el.is_null() {
            continue;
        }
        // 基本类型数组：一次 region 读，从首个差异处原地覆盖槽位。
        // `write`/`decodeByteArray` 这类只读实参的调用占大多数，Java 没改过时
        // 连一个 Value 都不会新建；改过也只重写变动的那一段，不重建整个向量。
        let prim = prim_elem_name(&items.elem_type()).or_else(|| array_component_name(env, &el));
        if prim.is_none() && !may_mutate_objects {
            continue;
        }
        if let Some(name) = prim {
            if prim_array_sync(env, &el, &name, &mut items.borrow_mut()) {
                continue;
            }
        }
        let read = (|| -> Result<Vec<Value>, String> {
            let boxed = call_bridge(
                env,
                "boxArray",
                SIG_BOX_ARRAY,
                &[JValue::Object(&el)],
                "array write-back",
            )?;
            if boxed.is_null() {
                return Ok(Vec::new());
            }
            let boxed = unsafe { JObjectArray::from_raw(boxed.as_raw()) };
            let len = env.get_array_length(&boxed).map_err(|e| e.to_string())?;
            let mut out = Vec::with_capacity(len as usize);
            // 元素的局部引用用完即弃：按批开帧，否则 512 个元素就会撑爆
            // 调用方帧的局部引用表（`local reference table overflow` 直接 abort）。
            let mut j = 0;
            while j < len {
                let end = (j + SYNC_BATCH).min(len);
                env.push_local_frame(SYNC_BATCH)
                    .map_err(|e| e.to_string())?;
                let batch = (|| -> Result<(), String> {
                    for k in j..end {
                        let e = env
                            .get_object_array_element(&boxed, k)
                            .map_err(|err| err.to_string())?;
                        out.push(from_java_inner(env, e)?);
                    }
                    Ok(())
                })();
                // 无论本批成败都要把帧弹掉；失败时优先上报本批的错误。
                let popped = unsafe { env.pop_local_frame(&JObject::null()) };
                if let Err(msg) = batch {
                    return Err(msg);
                }
                popped.map_err(|e| e.to_string())?;
                j = end;
            }
            Ok(out)
        })();
        let vals = read?;
        let mut items = items.borrow_mut();
        // 直接移动元素，避免逐个 clone 一份新的 Value
        for (slot, v) in items.iter_mut().zip(vals) {
            *slot = v;
        }
    }
    Ok(())
}

/// 高频实例方法的快路径：`StringBuilder.append/toString`、`List.size/isEmpty/get/add`。
///
/// 直接用缓存的 `JMethodID` 调 `call_method`，不经过 `JavaBridge.invoke`。
/// 返回 `None` 表示这个调用不适合快路径（实参形态不常见、目标不是这几个类），
/// 交给反射路径，报错行为与之前完全一致。
fn fast_instance(
    env: &mut JNIEnv,
    target: &Value,
    method: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    let Value::Obj(g) = target else {
        return None;
    };
    if !matches!(
        method,
        "append" | "toString" | "size" | "isEmpty" | "get" | "add" | "length" | "charAt" | "put"
    ) {
        return None;
    }
    let f = fast_ids(env)?;
    let obj = g.load(env);
    let ctx = Ctx::Pair("invoke ", method);
    // 类判定走 ObjRef 缓存：判定过就不再跨 JNI 做 IsInstanceOf。
    let flags = g.fast_flags(env, &obj, f);
    if flags & 1 != 0 {
        match (method, args) {
            ("append", [v]) => {
                // 按实参类型选重载；脚本数组可能是 `char[]`（Kotlin 侧会匹配 `append(char[])`），
                // null 在 Java 里也有歧义，这两种留给反射路径。
                let (id, arg) = match v {
                    Value::Int(i) if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 => {
                        (f.sb_append_int, JValue::Int(*i as i32))
                    }
                    Value::Byte(i) | Value::Short(i) => (f.sb_append_int, JValue::Int(*i as i32)),
                    Value::Int(i) | Value::Long(i) => (f.sb_append_long, JValue::Long(*i)),
                    Value::Char(c) => (f.sb_append_char, JValue::Char(*c)),
                    Value::Bool(b) => (f.sb_append_bool, JValue::Bool(*b as u8)),
                    Value::Float(d) => (f.sb_append_double, JValue::Double(*d)),
                    Value::Float32(x) => (f.sb_append_float, JValue::Float(*x)),
                    Value::Null | Value::Array(_) => return None,
                    // 字符串和其余对象要先转成局部引用，单独在下面处理
                    _ => {
                        let a = match v {
                            Value::Str(s) => new_string(env, s).map(|j| j.into()),
                            _ => to_java(env, v),
                        };
                        let a = match a {
                            Ok(a) => a,
                            Err(e) => return Some(Err(e)),
                        };
                        let id = if matches!(v, Value::Str(_)) {
                            f.sb_append_str
                        } else {
                            f.sb_append_obj
                        };
                        let r = call1(env, &obj, id, ReturnType::Object, JValue::Object(&a));
                        return Some(fast_result(env, ctx, r).map(|_| target.clone()));
                    }
                };
                let r = call1(env, &obj, id, ReturnType::Object, arg);
                return Some(fast_result(env, ctx, r).map(|_| target.clone()));
            }
            ("toString", []) => {
                let r = call0(env, &obj, f.sb_to_string, ReturnType::Object);
                return Some(fast_result(env, ctx, r).and_then(|ret| fast_string(env, ret)));
            }
            ("length", []) => {
                let r = call0(env, &obj, f.sb_length, INT);
                return Some(fast_result(env, ctx, r).map(|v| match v {
                    JValueOwned::Int(i) => Value::Int(i as i64),
                    _ => Value::Int(0),
                }));
            }
            _ => return None,
        }
    }
    if flags & 2 != 0 {
        match (method, args) {
            // Map 的键值允许 null，但 to_java(Null) 的装箱交给反射路径更稳妥；
            // 非 null 时与反射路径语义一致（put/get 都是单一非重载签名）。
            ("put", [k, v]) if !matches!(k, Value::Null) && !matches!(v, Value::Null) => {
                let kk = match to_java(env, k) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                let vv = match to_java(env, v) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                let r = call2(
                    env,
                    &obj,
                    f.map_put,
                    ReturnType::Object,
                    JValue::Object(&kk),
                    JValue::Object(&vv),
                );
                return Some(fast_result(env, ctx, r).and_then(|ret| fast_object(env, ret)));
            }
            ("get", [k]) if !matches!(k, Value::Null) => {
                let kk = match to_java(env, k) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                let r = call1(
                    env,
                    &obj,
                    f.map_get,
                    ReturnType::Object,
                    JValue::Object(&kk),
                );
                return Some(fast_result(env, ctx, r).and_then(|ret| fast_object(env, ret)));
            }
            ("size", []) => {
                let r = call0(env, &obj, f.map_size, INT);
                return Some(fast_result(env, ctx, r).map(|v| match v {
                    JValueOwned::Int(i) => Value::Int(i as i64),
                    _ => Value::Int(0),
                }));
            }
            _ => return None,
        }
    }
    if flags & 4 != 0 {
        match (method, args) {
            ("size", []) => {
                let r = call0(env, &obj, f.list_size, INT);
                return Some(fast_result(env, ctx, r).map(|v| match v {
                    JValueOwned::Int(i) => Value::Int(i as i64),
                    _ => Value::Int(0),
                }));
            }
            ("isEmpty", []) => {
                let r = call0(env, &obj, f.list_is_empty, ReturnType::Primitive(Primitive::Boolean));
                return Some(fast_result(env, ctx, r).map(|v| match v {
                    JValueOwned::Bool(b) => Value::Bool(b != 0),
                    _ => Value::Bool(false),
                }));
            }
            ("get", [Value::Int(i)]) if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 => {
                let r = call1(env, &obj, f.list_get, ReturnType::Object, JValue::Int(*i as i32));
                return Some(fast_result(env, ctx, r).and_then(|ret| fast_object(env, ret)));
            }
            ("add", [v]) if !matches!(v, Value::Null) => {
                let a = match to_java(env, v) {
                    Ok(a) => a,
                    Err(e) => return Some(Err(e)),
                };
                let r = call1(env, &obj, f.list_add, ReturnType::Primitive(Primitive::Boolean), JValue::Object(&a));
                return Some(fast_result(env, ctx, r).map(|x| match x {
                    JValueOwned::Bool(b) => Value::Bool(b != 0),
                    _ => Value::Bool(false),
                }));
            }
            _ => return None,
        }
    }
    if flags & 8 != 0 {
        match (method, args) {
            ("length", []) => {
                let r = call0(env, &obj, f.string_length, INT);
                return Some(fast_result(env, ctx, r).map(|v| match v {
                    JValueOwned::Int(i) => Value::Int(i as i64),
                    _ => Value::Int(0),
                }));
            }
            // 越界不在这里预检：让 JVM 抛原本的 StringIndexOutOfBoundsException，
            // fast_result 会把它转成与反射路径一致的错误。
            ("charAt", [Value::Int(i)]) if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 => {
                let r = call1(
                    env,
                    &obj,
                    f.string_char_at,
                    ReturnType::Primitive(Primitive::Char),
                    JValue::Int(*i as i32),
                );
                return Some(fast_result(env, ctx, r).map(|v| match v {
                    // Value::Char 存 u16（代理项原样保留），JValueOwned::Char 就是 u16。
                    JValueOwned::Char(c) => Value::Char(c),
                    _ => Value::Char(0),
                }));
            }
            _ => return None,
        }
    }
    None
}

/// 快路径的单实参调用；方法 ID 来自 [`build_fast_ids`] 的签名查找，实参与签名一致。
fn call1<'local>(
    env: &mut JNIEnv<'local>,
    obj: &JObject,
    id: JMethodID,
    ret: ReturnType,
    arg: JValue,
) -> jni::errors::Result<JValueOwned<'local>> {
    let raw = [arg.as_jni()];
    unsafe { env.call_method_unchecked(obj, id, ret, &raw) }
}

/// 快路径的双实参调用（`Map.put`）。
fn call2<'local>(
    env: &mut JNIEnv<'local>,
    obj: &JObject,
    id: JMethodID,
    ret: ReturnType,
    a1: JValue,
    a2: JValue,
) -> jni::errors::Result<JValueOwned<'local>> {
    let raw = [a1.as_jni(), a2.as_jni()];
    unsafe { env.call_method_unchecked(obj, id, ret, &raw) }
}

/// 快路径的无实参调用。
fn call0<'local>(
    env: &mut JNIEnv<'local>,
    obj: &JObject,
    id: JMethodID,
    ret: ReturnType,
) -> jni::errors::Result<JValueOwned<'local>> {
    unsafe { env.call_method_unchecked(obj, id, ret, &[]) }
}

/// 快路径调用的收尾：Java 抛异常时转成错误（与反射路径一致：保留异常对象供 `catch` 绑定，
/// 文案用异常自己的 `toString()`）。
fn fast_result<'local>(
    env: &mut JNIEnv<'local>,
    ctx: Ctx<'_>,
    r: jni::errors::Result<JValueOwned<'local>>,
) -> Result<JValueOwned<'local>, String> {
    let r = match r {
        Ok(v) => v,
        Err(e) => {
            return Err(take_exception(env, ctx).unwrap_or_else(|| format!("{ctx}: {e}")));
        }
    };
    match take_exception(env, ctx) {
        Some(msg) => Err(msg),
        None => Ok(r),
    }
}

/// 把 `Object` 返回值转成脚本值：String 直接取，其余交给通用转换（分类仍由 Kotlin 给出）。
fn fast_object<'local>(env: &mut JNIEnv<'local>, ret: JValueOwned<'local>) -> Result<Value, String> {
    let ret = take_obj(ret);
    if ret.is_null() {
        return Ok(Value::Null);
    }
    let is_str = match fast_ids(env) {
        Some(f) => env.is_instance_of(&ret, &f.string).unwrap_or(false),
        None => false,
    };
    if is_str {
        return fast_string(env, JValueOwned::Object(ret));
    }
    from_java(env, ret)
}

fn fast_string(env: &mut JNIEnv, ret: JValueOwned) -> Result<Value, String> {    let ret = take_obj(ret);
    if ret.is_null() {
        return Ok(Value::Null);
    }
    let js: JString = ret.into();
    Ok(Value::Str(get_string(env, &js)?.into()))
}

pub fn invoke(
    env: &mut JNIEnv,
    target: &Value,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    scoped(env, 16, |env| invoke_inner(env, target, method, args))
}

fn invoke_inner(
    env: &mut JNIEnv,
    target: &Value,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    if let Some(r) = fast_instance(env, target, method, args) {
        return r;
    }
    let obj = to_java(env, target)?;
    let name = new_string(env, method)?;
    let arr = args_array(env, args)?;
    let (kind, ret) = call_bridge_ret(
        env,
        "invokeRet",
        SIG_INVOKE_RET,
        &[
            JValue::Object(&obj),
            JValue::Object(&name),
            JValue::Object(&arr),
        ],
        Ctx::Pair("invoke ", method),
    )?;
    sync_args_back(env, &arr, args, method)?;
    // builder 链（`sb.append(x).append(y)`）每次都返回 this：直接复用原来的
    // GlobalRef，省掉一次 NewGlobalRef + DeleteGlobalRef 和全局引用表的增删。
    if matches!(target, Value::Obj(_)) && env.is_same_object(&obj, &ret).unwrap_or(false) {
        return Ok(target.clone());
    }
    from_java_kind(env, kind, ret)
}

/// `super.m()`：脚本类继承 Java 类时，经宿主对 Java 父类做非虚调用。
pub fn super_invoke(
    env: &mut JNIEnv,
    obj: &JObject,
    super_class: &str,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    scoped(env, 16, |env| {
        let sc = new_string(env, super_class)?;
        let name = new_string(env, method)?;
        let arr = args_array(env, args)?;
        let (kind, ret) = call_bridge_ret(
            env,
            "superInvokeRet",
            "(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/Object;)Lme/lengyu/rbsh/engine/RetHolder;",
            &[
                JValue::Object(obj),
                JValue::Object(&sc),
                JValue::Object(&name),
                JValue::Object(&arr),
            ],
            Ctx::Pair("super ", method),
        )?;
        from_java_kind(env, kind, ret)
    })
}

/// `java.lang.reflect.Array` 的读写直接作用在脚本数组上。
///
/// 脚本数组跨 JNI 时会被装箱成 `Object[]`，`Array.getInt/setInt` 之类
/// 会因组件类型不符而抛 IllegalArgumentException，因此在解释器内实现。
fn array_reflect(method: &str, args: &[Value]) -> Option<Result<Value, String>> {
    let Value::Array(items) = args.first()? else {
        return None;
    };
    if method == "getLength" {
        return Some(Ok(Value::Int(items.borrow().len() as i64)));
    }
    let is_get = matches!(
        method,
        "get" | "getInt" | "getLong" | "getShort" | "getByte" | "getDouble" | "getFloat"
            | "getBoolean" | "getChar"
    );
    let is_set = matches!(
        method,
        "set" | "setInt" | "setLong" | "setShort" | "setByte" | "setDouble" | "setFloat"
            | "setBoolean" | "setChar"
    );
    if !is_get && !is_set {
        return None;
    }
    let idx = match args.get(1) {
        Some(Value::Int(i) | Value::Byte(i) | Value::Short(i)) => *i,
        _ => return None,
    };
    let len = items.borrow().len() as i64;
    if idx < 0 || idx >= len {
        return Some(Err(format!(
            "java.lang.ArrayIndexOutOfBoundsException: Index {idx} out of bounds for length {len}"
        )));
    }
    if is_get {
        let v = items.borrow()[idx as usize].clone();
        return Some(Ok(reflect_narrow(method, &v)));
    }
    let Some(v) = args.get(2) else {
        return Some(Err(format!("Array.{method} is missing the value argument")));
    };
    let v = reflect_narrow(&method.replace("set", "get"), v);
    items.borrow_mut()[idx as usize] = v;
    Some(Ok(Value::Null))
}

/// 按反射方法名把值窄化成对应基本类型（`getInt`/`setInt` 等）。
fn reflect_narrow(method: &str, v: &Value) -> Value {
    let as_i = match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => *i,
        Value::Float(f) => *f as i64,
        Value::Float32(f) => *f as i64,
        Value::Char(c) => *c as i64,
        Value::Bool(b) => *b as i64,
        _ => 0,
    };
    match method {
        "getInt" => Value::Int(as_i as i32 as i64),
        "getShort" => Value::Short(as_i as i16 as i64),
        "getByte" => Value::Byte(as_i as i8 as i64),
        "getLong" => Value::Long(as_i),
        "getDouble" => Value::Float(match v {
            Value::Float(f) => *f,
            Value::Float32(f) => *f as f64,
            _ => as_i as f64,
        }),
        "getFloat" => Value::Float32(match v {
            Value::Float(f) => *f as f32,
            Value::Float32(f) => *f,
            _ => as_i as f32,
        }),
        "getBoolean" => Value::Bool(match v {
            Value::Bool(b) => *b,
            Value::Int(i) | Value::Byte(i) | Value::Short(i) => *i != 0,
            _ => false,
        }),
        "getChar" => Value::Char((as_i & 0xFFFF) as u16),
        _ => v.clone(),
    }
}

fn as_long(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i),
        Value::Char(c) => Some(*c as i64),
        _ => None,
    }
}

fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) | Value::Byte(i) | Value::Short(i) => Some(*i),
        Value::Char(c) => Some(*c as i64),
        _ => None,
    }
}

/// 把数值实参按 Java 数值拓宽规则转成 `double`（int/long/float 都可拓宽）。
fn as_f64_arg(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        Value::Float32(f) => Some(*f as f64),
        Value::Char(c) => Some(*c as f64),
        _ => None,
    }
}

/// Java `Math.min` / `Math.max` 的浮点语义。
///
/// 与 `f64::min` 的差异有两处：任一实参是 NaN 时结果必为 NaN；
/// -0.0 严格小于 +0.0（`-0.0 == 0.0` 在 IEEE 比较里是 true，不能直接拿来选）。
fn jminmax(is_min: bool, a: f64, b: f64) -> f64 {
    if a.is_nan() {
        return a;
    }
    if a == 0.0 && b == 0.0 {
        return if is_min {
            if b.is_sign_negative() { b } else { a }
        } else if a.is_sign_negative() {
            b
        } else {
            a
        };
    }
    if is_min {
        if a <= b { a } else { b }
    } else if a >= b {
        a
    } else {
        b
    }
}

fn simple_name(class: &str) -> &str {
    class.rsplit('.').next().unwrap_or(class)
}

/// `System.nanoTime` 只保证单调，起点任意；取进程内第一次调用为基准。
fn now_nanos() -> i64 {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    BASE.get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as i64
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 按 Java 的规则解析整数：可选正负号 + 指定进制数字，不允许空白与下划线。
/// 非法或越界时返回 None，让调用方退回 JVM 抛 `NumberFormatException`。
fn parse_java_int(s: &str, radix: u32, bits: u32) -> Option<i64> {
    if !(2..=36).contains(&radix) {
        return None;
    }
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() {
        return None;
    }
    let mut acc: i128 = 0;
    for ch in digits.chars() {
        acc = acc * radix as i128 + ch.to_digit(radix)? as i128;
        if acc > 1i128 << 63 {
            return None;
        }
    }
    let v = if neg { -acc } else { acc };
    if bits == 32 && (v < i32::MIN as i128 || v > i32::MAX as i128) {
        return None;
    }
    if v < i64::MIN as i128 || v > i64::MAX as i128 {
        return None;
    }
    Some(v as i64)
}

/// `Integer/Long.toString/toHexString/toOctalString/toBinaryString`。
fn to_radix_string(v: i64, method: &str, bits: u32) -> String {
    // 这四个方法都按无符号位模式输出，32 位时不能直接用 i64。
    let u = if bits == 32 {
        (v as i32 as u32) as u64
    } else {
        v as u64
    };
    match method {
        "toHexString" => format!("{u:x}"),
        "toOctalString" => format!("{u:o}"),
        "toBinaryString" => format!("{u:b}"),
        _ => {
            if bits == 32 {
                (v as i32).to_string()
            } else {
                v.to_string()
            }
        }
    }
}

/// `System.arraycopy`：脚本数组在解释器内部直接搬，避免跨 JNI 装箱。
/// 参数不合法时返回 None，交给 JVM 抛原本的异常。
fn system_arraycopy(args: &[Value]) -> Option<Value> {
    let Value::Array(src) = args.first()? else {
        return None;
    };
    let Value::Array(dst) = args.get(2)? else {
        return None;
    };
    let sp = as_long(args.get(1)?)?;
    let dp = as_long(args.get(3)?)?;
    let len = as_long(args.get(4)?)?;
    if sp < 0 || dp < 0 || len < 0 {
        return None;
    }
    // 组件类型不同的对象数组本应抛 ArrayStoreException，这类情况交回 JVM。
    if let (Some(a), Some(b)) = (src.elem_type(), dst.elem_type()) {
        if a != b {
            return None;
        }
    }
    // 允许源和目标重叠：先把源切片复制出来，再写目标。
    let chunk: Vec<Value> = {
        let s = src.borrow();
        let end = sp.checked_add(len)?;
        if end > s.len() as i64 {
            return None;
        }
        s[sp as usize..end as usize].to_vec()
    };
    let mut d = dst.borrow_mut();
    // 与源端一致用 checked_add：`dp + len` 在 i64 上回绕后会通过检查，
    // 之后 `dp as usize + i` 索引越界 panic。
    if dp.checked_add(len)? > d.len() as i64 {
        return None;
    }
    for (i, v) in chunk.into_iter().enumerate() {
        d[dp as usize + i] = v;
    }
    Some(Value::Null)
}

/// 内建快路径对应的规范类名。
///
/// `is_pure_static` 只按简单名匹配，所以调用方还要确认名字实际解析到这个类本身，
/// 避免 `com.foo.Math.sqrt` 被当成 `java.lang.Math.sqrt`。
pub fn builtin_class_path(name: &str) -> Option<&'static str> {
    match name {
        "System" => Some("java.lang.System"),
        "Math" => Some("java.lang.Math"),
        "StrictMath" => Some("java.lang.StrictMath"),
        "Integer" => Some("java.lang.Integer"),
        "Long" => Some("java.lang.Long"),
        "String" => Some("java.lang.String"),
        _ => None,
    }
}

/// 该静态方法是否由 [`builtin_static`] 完全在 Rust 内实现。
///
/// 解释器用它在类名解析之前做快速判定：命中就不必 `FindClass`，也不必
/// 走 Kotlin 侧的反射调用。必须与 `builtin_static` 支持的集合保持一致。
pub fn is_pure_static(class: &str, method: &str) -> bool {
    match (simple_name(class), method) {
        ("System", "currentTimeMillis" | "nanoTime" | "arraycopy") => true,
        ("Math" | "StrictMath", "abs" | "min" | "max" | "sqrt" | "floor" | "ceil") => true,
        ("String", "valueOf") => true,
        (
            "Integer",
            "rotateLeft" | "rotateRight" | "parseInt" | "toHexString" | "toOctalString"
            | "toBinaryString" | "toString",
        ) => true,
        (
            "Long",
            "rotateLeft" | "rotateRight" | "parseLong" | "toHexString" | "toOctalString"
            | "toBinaryString" | "toString",
        ) => true,
        _ => false,
    }
}

/// 少数高频静态方法的快路径。
///
/// 普通静态调用要走 Kotlin 反射（解析类、匹配重载、装箱、`Method.invoke`），
/// 实测每次约 20µs；哈希、PoW 这类在循环里反复调用位运算方法的脚本，
/// 开销几乎全部耗在这条链路上。纯数值、语义完全确定的方法在这里直接算，
/// 实参类型或个数不匹配时返回 None，退回反射路径以保证报错行为不变。
pub(crate) fn builtin_static(class: &str, method: &str, args: &[Value]) -> Option<Value> {
    let simple = simple_name(class);
    match (simple, method) {
        // ---- String.valueOf：按实参类型对应 Java 的重载（byte/short 拓宽到 int）。
        // float/double 的字符串形式分别走 Float.toString / Double.toString 的实现；
        // char 单独走 encode_units（代理项原样保留）。char[] 数组全为 char 时也在
        // Rust 内完成；其余对象 / 数组 / 脚本类实例要跨桥做 toString，返回 None
        // 交给反射路径保证行为不变。
        ("String", "valueOf") => match args.first()? {
            Value::Str(s) => Some(Value::Str(s.clone())),
            Value::Null => Some(Value::Str("null".into())),
            Value::Int(i) | Value::Byte(i) | Value::Short(i) => {
                Some(Value::Str((*i as i32).to_string().into()))
            }
            Value::Long(i) => Some(Value::Str(i.to_string().into())),
            Value::Char(c) => Some(Value::Str(encode_units(&[*c]).into())),
            Value::Bool(b) => Some(Value::Str(if *b { "true" } else { "false" }.into())),
            Value::Float(d) => Some(Value::Str(fmt_float(*d).into())),
            Value::Float32(f) => Some(Value::Str(fmt_float32(*f).into())),
            Value::Array(items) => {
                let all_char: Option<Vec<u16>> = items
                    .borrow()
                    .iter()
                    .map(|v| match v {
                        Value::Char(c) => Some(*c),
                        _ => None,
                    })
                    .collect();
                all_char.map(|units| Value::Str(encode_units(&units).into()))
            }
            _ => None,
        },
        // ---- System：时间与数组拷贝全部在 Rust 内完成，循环里可以做到零跨桥
        ("System", "currentTimeMillis") if args.is_empty() => Some(Value::Long(now_millis())),
        ("System", "nanoTime") if args.is_empty() => Some(Value::Long(now_nanos())),
        ("System", "arraycopy") => system_arraycopy(args),
        // ---- Math / StrictMath：IEEE 语义确定的几个
        ("Math" | "StrictMath", "sqrt" | "floor" | "ceil") => {
            let d = match args.first()? {
                Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => *i as f64,
                Value::Float(f) => *f,
                Value::Float32(f) => *f as f64,
                _ => return None,
            };
            Some(Value::Float(match method {
                "sqrt" => d.sqrt(),
                "floor" => d.floor(),
                _ => d.ceil(),
            }))
        }
        // ---- 整数解析与进制转换（解析失败返回 None，让 JVM 抛原本的异常）
        ("Integer", "parseInt") => {
            let Value::Str(s) = args.first()? else {
                return None;
            };
            let radix = match args.get(1) {
                Some(v) => as_int(v)? as u32,
                None => 10,
            };
            Some(Value::Int(parse_java_int(s, radix, 32)? as i32 as i64))
        }
        ("Long", "parseLong") => {
            let Value::Str(s) = args.first()? else {
                return None;
            };
            let radix = match args.get(1) {
                Some(v) => as_int(v)? as u32,
                None => 10,
            };
            Some(Value::Long(parse_java_int(s, radix, 64)?))
        }
        ("Integer" | "Long", "toHexString" | "toOctalString" | "toBinaryString"
            | "toString")
            if args.len() == 1 =>
        {
            let (v, bits) = match simple {
                "Integer" => (as_int(args.first()?)?, 32),
                _ => (as_long(args.first()?)?, 64),
            };
            Some(Value::Str(to_radix_string(v, method, bits).into()))
        }
        ("Long", "rotateLeft") | ("Long", "rotateRight") => {
            let v = as_long(args.first()?)? as u64;
            let d = as_long(args.get(1)?)? as u32;
            Some(Value::Long(if method == "rotateLeft" {
                v.rotate_left(d) as i64
            } else {
                v.rotate_right(d) as i64
            }))
        }
        ("Integer", "rotateLeft") | ("Integer", "rotateRight") => {
            let v = as_int(args.first()?)? as i32;
            let d = as_int(args.get(1)?)? as u32;
            Some(Value::Int(if method == "rotateLeft" {
                v.rotate_left(d) as i64
            } else {
                v.rotate_right(d) as i64
            }))
        }
        ("Math", "abs") | ("StrictMath", "abs") => Some(match args.first()? {
            // Java 的 abs(int) 在 MIN_VALUE 上溢出返回 MIN_VALUE，必须按 32 位取绝对值
            Value::Int(i) | Value::Byte(i) | Value::Short(i) => Value::Int((*i as i32).wrapping_abs() as i64),
            Value::Long(i) => Value::Long(i.wrapping_abs()),
            Value::Char(c) => Value::Int(*c as i64),
            Value::Float32(f) => Value::Float32(f.abs()),
            Value::Float(f) => Value::Float(f.abs()),
            _ => return None,
        }),
        // Math.min / Math.max：int / long / float / double 四个重载都要与 Java 一致。
        // 浮点不能用 `f64::min`：Java 规定 NaN 传染、且 -0.0 严格小于 +0.0，
        // 直接用数值比较会在这两种情况下与 JVM 分叉。
        ("Math", "min" | "max") | ("StrictMath", "min" | "max") => {
            let a = args.first()?;
            let b = args.get(1)?;
            let is_min = method == "min";
            // 重载选择与 Java 一致：有 double 实参取 double 版本，否则有 float 取 float，
            // 再退到 int / long（有 long 实参就取 long）。
            let double_arg = matches!(a, Value::Float(_)) || matches!(b, Value::Float(_));
            let float_arg = !double_arg
                && (matches!(a, Value::Float32(_)) || matches!(b, Value::Float32(_)));
            if double_arg {
                return Some(Value::Float(jminmax(
                    is_min,
                    as_f64_arg(a)?,
                    as_f64_arg(b)?,
                )));
            }
            if float_arg {
                return Some(Value::Float32(jminmax(
                    is_min,
                    as_f64_arg(a)?,
                    as_f64_arg(b)?,
                ) as f32));
            }
            let pick = |x: i64, y: i64| {
                if is_min == (x <= y) {
                    x
                } else {
                    y
                }
            };
            if matches!(a, Value::Long(_)) || matches!(b, Value::Long(_)) {
                Some(Value::Long(pick(as_long(a)?, as_long(b)?)))
            } else {
                Some(Value::Int(pick(as_int(a)?, as_int(b)?)))
            }
        }
        _ => None,
    }
}

/// `Integer.valueOf(int)` / `Long.valueOf(long)`：直接用缓存的 `valueOf` 方法 ID 装箱，
/// 不经过 Kotlin 反射。其它重载（如 `valueOf(String)`）返回 `None` 交给反射路径。
fn builtin_value_of(class: &str, method: &str, args: &[Value]) -> Option<(Boxed, i64)> {
    if method != "valueOf" || args.len() != 1 {
        return None;
    }
    match (class, &args[0]) {
        ("Integer", Value::Int(i)) if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 => {
            Some((Boxed::Int, *i))
        }
        ("Long", Value::Long(i)) => Some((Boxed::Long, *i)),
        _ => None,
    }
}

/// 名字是否正好指向内建类本身（允许还没解析的简单名）。
///
/// `com.foo.Math` 的简单名也是 `Math`，不能拿它走内建快路径。
fn is_builtin_target(class: &str) -> bool {
    let simple = simple_name(class);
    match builtin_class_path(simple) {
        Some(c) => class == c || class == simple,
        None => false,
    }
}

pub fn call_static(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    if is_builtin_target(class) {
        if let Some(v) = builtin_static(class, method, args) {
            return Ok(v);
        }
        if let Some(r) = builtin_value_of(simple_name(class), method, args) {
            let (k, i) = r;
            let arg = match k {
                Boxed::Int => JValue::Int(i as i32),
                _ => JValue::Long(i),
            };
            let boxed = box_prim(env, k, arg)?;
            // 与反射路径一致：包装类返回值回到脚本时拆成基本类型。
            return from_java(env, boxed);
        }
    }
    if class == "java.lang.reflect.Array" {
        if let Some(r) = array_reflect(method, args) {
            return r;
        }
    }
    scoped(env, 16, |env| call_static_inner(env, class, method, args))
}

fn call_static_inner(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    let cls = new_string(env, class)?;
    let name = new_string(env, method)?;
    let arr = args_array(env, args)?;
    let (kind, ret) = call_bridge_ret(
        env,
        "callStaticRet",
        SIG_STATIC_RET,
        &[
            JValue::Object(&cls),
            JValue::Object(&name),
            JValue::Object(&arr),
        ],
        Ctx::Quad("invoke static method ", class, ".", method),
    )?;
    sync_args_back(env, &arr, args, method)?;
    from_java_kind(env, kind, ret)

}


pub fn get_static_field(env: &mut JNIEnv, class: &str, name: &str) -> Result<Value, String> {
    scoped(env, 8, |env| get_static_field_inner(env, class, name))
}

fn get_static_field_inner(
    env: &mut JNIEnv,
    class: &str,
    name: &str,
) -> Result<Value, String> {
    let cls = new_string(env, class)?;
    let field = new_string(env, name)?;
    let ret = call_bridge_ret(
        env,
        "getStaticFieldRet",
        SIG_STATIC_FIELD_RET,
        &[JValue::Object(&cls), JValue::Object(&field)],
        Ctx::Quad("read static field ", class, ".", name),
    )?;
    from_java_kind(env, ret.0, ret.1)
}

pub fn get_field(env: &mut JNIEnv, target: &Value, name: &str) -> Result<Value, String> {
    scoped(env, 8, |env| get_field_inner(env, target, name))
}

fn get_field_inner(env: &mut JNIEnv, target: &Value, name: &str) -> Result<Value, String> {
    let obj = to_java(env, target)?;
    let field = new_string(env, name)?;
    let ret = call_bridge_ret(
        env,
        "getFieldRet",
        SIG_FIELD_RET,
        &[JValue::Object(&obj), JValue::Object(&field)],
        Ctx::Pair("read field ", name),
    )?;
    from_java_kind(env, ret.0, ret.1)
}

pub fn iterate(env: &mut JNIEnv, v: &Value) -> Result<Vec<Value>, String> {
    scoped(env, 16, |env| iterate_inner(env, v))
}

fn iterate_inner(env: &mut JNIEnv, v: &Value) -> Result<Vec<Value>, String> {
    let obj = to_java(env, v)?;
    if obj.is_null() {
        return Err("java.lang.NullPointerException: cannot iterate over null".to_string());
    }
    let ret = call_bridge(
        env,
        "iterate",
        SIG_ITERATE,
        &[JValue::Object(&obj)],
        "iterate",
    )?;
    if ret.is_null() {
        return Err(format!("{} is not iterable", to_string_value(env, v)));
    }
    let arr: jni::objects::JObjectArray =
        unsafe { jni::objects::JObjectArray::from_raw(ret.as_raw()) };
    let len = env.get_array_length(&arr).map_err(|e| e.to_string())?;
    let mut items = Vec::with_capacity(len as usize);
    // 逐元素的局部引用与递归转换产物都要占引用表槽位，元素超过 ART 上限
    // （512）会直接 abort。与 from_java_inner 的 Array 分支同样分帧。
    const CHUNK: usize = 256;
    let mut start = 0usize;
    while start < len as usize {
        let end = (start + CHUNK).min(len as usize);
        let part = scoped(env, CHUNK as i32 + 8, |e| {
            let mut part = Vec::with_capacity(end - start);
            for i in start..end {
                let el = e
                    .get_object_array_element(&arr, i as i32)
                    .map_err(|err| err.to_string())?;
                part.push(from_java_inner(e, el)?);
            }
            Ok(part)
        })?;
        items.extend(part);
        start = end;
    }
    Ok(items)
}

/// 惰性 for-each 第一步：对 `Iterable` 取 `iterator()` 并存成全局引用。
///
/// 返回 `Ok(None)` 表示这个对象不能按迭代器走（数组、基本类型等），调用方退回
/// `iterate` 全量物化。迭代器不以数组形式落盘，所以无限 / 惰性序列不会 OOM。
pub fn make_iter(env: &mut JNIEnv, v: &Value) -> Result<Option<Value>, String> {
    scoped(env, 8, |env| {
        let obj = to_java(env, v)?;
        if obj.is_null() {
            return Err(
                "java.lang.NullPointerException: cannot iterate over null".to_string()
            );
        }
        // 先查方法 ID：对象没有 iterator 方法时 ART 抛 NoSuchMethodError，
        // 这里静默清掉并按「不可迭代」处理，由调用方决定退回物化还是报错。
        let cls = env.get_object_class(&obj).map_err(|e| e.to_string())?;
        let mid = match env.get_method_id(&cls, "iterator", "()Ljava/util/Iterator;") {
            Ok(m) => m,
            Err(_) => {
                let _ = take_exception_quiet(env, "iterator");
                return Ok(None);
            }
        };
        // 方法 ID 取自 obj 自己的类，调用对象类型一定匹配。
        let it = match unsafe { env.call_method_unchecked(&obj, mid, ReturnType::Object, &[]) } {
            Ok(r) => match r.l() {
                Ok(o) => o,
                Err(_) => return Ok(None),
            },
            Err(_) => {
                let thrown = take_exception(env, "iterator");
                return match thrown {
                    Some(msg) => Err(msg),
                    None => Ok(None),
                };
            }
        };
        if it.is_null() {
            return Ok(None);
        }
        let g = env.new_global_ref(&it).map_err(|e| e.to_string())?.into();
        Ok(Some(Value::Obj(g)))
    })
}

/// 惰性 for-each 每一步：有下一个元素就转换成脚本值，没有则返回 `None`。
pub fn iter_next(env: &mut JNIEnv, it: &Value) -> Result<Option<Value>, String> {
    scoped(env, 8, |env| {
        let obj = to_java(env, it)?;
        // hasNext / next 抛出的异常要在这里取走并登记，否则挂起异常会被当成下一次
        // Java 调用的错误，脚本的 catch 也绑不到真正的异常对象。
        let ctx = || Ctx::Pair("iterate ", "Iterator");
        let more = match env.call_method(&obj, "hasNext", "()Z", &[]) {
            Ok(v) => v,
            Err(e) => {
                return Err(take_exception(env, ctx()).unwrap_or_else(|| e.to_string()));
            }
        };
        let more = match more.z() {
            Ok(b) => b,
            Err(e) => return Err(e.to_string()),
        };
        if !more {
            return Ok(None);
        }
        let el = match env.call_method(&obj, "next", "()Ljava/lang/Object;", &[]) {
            Ok(v) => v,
            Err(e) => {
                return Err(take_exception(env, ctx()).unwrap_or_else(|| e.to_string()));
            }
        };
        let el = el.l().map_err(|e| e.to_string())?;
        from_java_inner(env, el).map(Some)
    })
}

/// 超过这个元素数的基本类型数组不再展开成脚本数组（每个元素占 32 字节），
/// 保持为 Java 数组本身，由脚本按下标逐个读写。
pub const LAZY_PRIM_ARRAY_ELEMS: i32 = 4096;

/// `v` 是否是没展开的 Java 数组。
pub fn is_java_array(env: &mut JNIEnv, v: &Value) -> bool {
    match v {
        Value::Obj(g) => scoped(env, 4, |env| {
            let obj = g.load(env);
            Ok(object_kind(env, &obj) == Kind::Array)
        })
        .unwrap_or(false),
        _ => false,
    }
}

/// 任意 Java 数组的长度（基本类型数组和对象数组都适用）；不是数组时返回 `None`。
fn raw_array_len(env: &JNIEnv, obj: &JObject) -> Option<i32> {
    // SAFETY: 只在调用方已确认 `obj` 是数组时调用；GetArrayLength 对任何数组都适用。
    let arr = unsafe { JObjectArray::from_raw(obj.as_raw()) };
    env.get_array_length(&arr).ok()
}

/// 没展开的 Java 数组本身（局部引用，只能在当前局部帧内使用）。
fn java_array_obj<'local>(env: &mut JNIEnv<'local>, v: &Value) -> Result<JObject<'local>, String> {
    match v {
        Value::Obj(g) => {
            let obj = g.load_res(env)?;
            if obj.is_null() {
                Err("java.lang.NullPointerException: array is null".to_string())
            } else {
                Ok(obj)
            }
        }
        _ => Err("java.lang.NullPointerException: array is null".to_string()),
    }
}

/// 没展开的 Java 数组的长度；不是数组时返回 `None`。
pub fn java_array_len(env: &mut JNIEnv, v: &Value) -> Option<i64> {
    let Value::Obj(g) = v else { return None };
    scoped(env, 4, |env| {
        let obj = g.load(env);
        Ok(raw_array_len(env, &obj).map(|n| n as i64))
    })
    .ok()
    .flatten()
}

/// 读没展开的 Java 数组的一个元素（`java.lang.reflect.Array.get`）。
pub fn java_array_get(env: &mut JNIEnv, v: &Value, n: i64) -> Result<Value, String> {
    scoped(env, 16, |env| {
        let obj = java_array_obj(env, v)?;
        check_array_index(env, &obj, n)?;
        let cls = class_ref(env, "java.lang.reflect.Array").ok_or("java.lang.reflect.Array not found")?;
        let mid = env
            .get_static_method_id(&cls, "get", "(Ljava/lang/Object;I)Ljava/lang/Object;")
            .map_err(|e| e.to_string())?;
        // SAFETY: 方法 ID 与签名、返回类型一一对应，参数类型与签名一致。
        let res = unsafe { env
            .call_static_method_unchecked(&cls, mid, ReturnType::Object, &[JValue::Object(&obj).as_jni(), JValue::Int(n as i32).as_jni()]) }
            .map_err(|e| e.to_string())?;
        if let Some(e) = take_exception(env, "java.lang.reflect.Array.get") {
            return Err(e);
        }
        from_java_inner(env, res.l().map_err(|e| e.to_string())?)
    })
}

fn check_array_index(env: &mut JNIEnv, obj: &JObject, n: i64) -> Result<(), String> {
    let Some(len) = raw_array_len(env, obj) else {
        return Err("not an array".to_string());
    };
    if n < 0 || n >= len as i64 {
        return Err(format!(
            "java.lang.ArrayIndexOutOfBoundsException: Index {n} out of bounds for length {len}"
        ));
    }
    Ok(())
}

/// 写没展开的 Java 数组的一个元素。基本类型数组必须用 `setByte` 这类专用方法，
/// 参数按组件类型换成对应的基本类型值。
pub fn java_array_set(env: &mut JNIEnv, v: &Value, n: i64, val: &Value) -> Result<(), String> {
    scoped(env, 16, |env| {
        let obj = java_array_obj(env, v)?;
        check_array_index(env, &obj, n)?;
        let cls = class_ref(env, "java.lang.reflect.Array").ok_or("java.lang.reflect.Array not found")?;
        // 基本类型数组的组件类型名不带 `[]`（`byte`），统一成 `byte[]` 形式再分派。
        let mut comp = array_component_name(env, &obj).unwrap_or_default();
        if !comp.contains("[]") {
            comp.push_str("[]");
        }
        let num = |want: &str| -> Result<f64, String> {
            Ok(match val {
                Value::Int(i) | Value::Byte(i) | Value::Short(i) => *i as f64,
                Value::Long(i) => *i as f64,
                Value::Float(f) => *f,
                Value::Float32(f) => *f as f64,
                Value::Char(c) => *c as f64,
                _ => return Err(format!("incompatible types: {want} required")),
            })
        };
        // (方法名, 返回值类型, 参数签名, 第三个参数)
        let call = |env: &mut JNIEnv, m: &str, rt: ReturnType, sig: &str, third: JValue| -> Result<(), String> {
            let mid = env.get_static_method_id(&cls, m, sig).map_err(|e| e.to_string())?;
            // SAFETY: 同 `java_array_get`。
            unsafe { env.call_static_method_unchecked(&cls, mid, rt, &[JValue::Object(&obj).as_jni(), JValue::Int(n as i32).as_jni(), third.as_jni()]) }
                .map_err(|e| e.to_string())?;
            match take_exception(env, "java.lang.reflect.Array.set") {
                Some(e) => Err(e),
                None => Ok(()),
            }
        };
        match comp.as_str() {
            "byte[]" => call(env, "setByte", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;IB)V", JValue::Byte(num("byte")? as i8)),
            "short[]" => call(env, "setShort", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;IS)V", JValue::Short(num("short")? as i16)),
            "int[]" => call(env, "setInt", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;II)V", JValue::Int(num("int")? as i32)),
            "long[]" => call(env, "setLong", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;IJ)V", JValue::Long(num("long")? as i64)),
            "float[]" => call(env, "setFloat", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;IF)V", JValue::Float(num("float")? as f32)),
            "double[]" => call(env, "setDouble", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;ID)V", JValue::Double(num("double")?)),
            "char[]" => call(env, "setChar", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;IC)V", JValue::Char(num("char")? as u16)),
            "boolean[]" => call(env, "setBoolean", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;IZ)V", JValue::Bool(matches!(val, Value::Bool(true)) as u8)),
            _ => {
                let elem = to_java(env, val)?;
                call(env, "set", ReturnType::Primitive(Primitive::Void), "(Ljava/lang/Object;ILjava/lang/Object;)V", JValue::Object(&elem))
            }
        }
    })
}

/// 判断两个 Java 对象是否是同一个对象（bsh 的 `==` 语义）。
pub fn same_object(env: &mut JNIEnv, a: &ObjRef, b: &ObjRef) -> bool {
    scoped(env, 4, |env| {
        let (a, b) = (a.load(env), b.load(env));
        Ok(env.is_same_object(&a, &b).unwrap_or(false))
    })
    .unwrap_or(false)
}

pub fn set_field(
    env: &mut JNIEnv,
    target: &Value,
    name: &str,
    v: &Value,
) -> Result<(), String> {
    scoped(env, 8, |env| set_field_inner(env, target, name, v))
}

fn set_field_inner(
    env: &mut JNIEnv,
    target: &Value,
    name: &str,
    v: &Value,
) -> Result<(), String> {
    let obj = to_java(env, target)?;
    let field = new_string(env, name)?;
    let val = to_java(env, v)?;
    let _ = call_bridge(
        env,
        "setField",
        SIG_SET_FIELD,
        &[
            JValue::Object(&obj),
            JValue::Object(&field),
            JValue::Object(&val),
        ],
        Ctx::Pair("write field ", name),
    )?;
    Ok(())
}

pub fn set_static_field(
    env: &mut JNIEnv,
    class: &str,
    name: &str,
    v: &Value,
) -> Result<(), String> {
    scoped(env, 8, |env| set_static_field_inner(env, class, name, v))
}

fn set_static_field_inner(
    env: &mut JNIEnv,
    class: &str,
    name: &str,
    v: &Value,
) -> Result<(), String> {
    let cls = new_string(env, class)?;
    let field = new_string(env, name)?;
    let val = to_java(env, v)?;
    let _ = call_bridge(
        env,
        "setStaticField",
        SIG_SET_STATIC,
        &[
            JValue::Object(&cls),
            JValue::Object(&field),
            JValue::Object(&val),
        ],
        Ctx::Quad("write static field ", class, ".", name),
    )?;
    Ok(())
}

pub fn to_string_value(env: &mut JNIEnv, target: &Value) -> String {
    scoped(env, 8, |env| to_string_value_inner(env, target))
        .unwrap_or_else(|e| format!("<{e}>"))
}

fn to_string_value_inner(env: &mut JNIEnv, target: &Value) -> Result<String, String> {
    let obj = to_java(env, target)?;
    let ret = call_bridge(
        env,
        "toStringValue",
        "(Ljava/lang/Object;)Ljava/lang/String;",
        &[JValue::Object(&obj)],
        "toString",
    )?;
    let js: JString = ret.into();
    Ok(get_string(env, &js).unwrap_or_else(|_| "<null>".to_string()))
}

pub fn is_class(env: &mut JNIEnv, name: &str) -> bool {
    // JNI 能直接找到的类名不必再跨桥问 Kotlin：热循环里每次静态调用前都会走到这里。
    // 数组名、基本类型名、嵌套类的点分写法等 JNI 找不到的，仍交给 Kotlin 判断。
    if class_ref(env, name).is_some() {
        return true;
    }
    scoped(env, 4, |env| is_class_inner(env, name)).unwrap_or(false)
}

fn is_class_inner(env: &mut JNIEnv, name: &str) -> Result<bool, String> {
    let s = new_string(env, name)?;
    call_bridge_bool(
        env,
        "isClass",
        SIG_IS_CLASS,
        &[JValue::Object(&s)],
        "isClass",
    )
}

/// 用已经转换好的实参数组判断静态方法是否存在。
fn has_static_method_with_args(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    arr: &JObject,
) -> Result<bool, String> {
    let cls = new_string(env, class)?;
    let name = new_string(env, method)?;
    call_bridge_bool(
        env,
        "hasStaticMethod",
        SIG_HAS_STATIC,
        &[
            JValue::Object(&cls),
            JValue::Object(&name),
            JValue::Object(arr),
        ],
        "hasStaticMethod",
    )
}

/// 有该静态方法就调用并返回 `Some(结果)`；`None` 表示没有这个静态方法。
///
/// 存在性检查和真正的调用共用同一份已转换的实参，
/// 不再把实参完整地 `to_java` 两遍。
pub fn call_static_if_present(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    if is_builtin_target(class) {
        if let Some(v) = builtin_static(class, method, args) {
            return Some(Ok(v));
        }
    }
    if class == "java.lang.reflect.Array" {
        if let Some(r) = array_reflect(method, args) {
            return Some(r);
        }
    }
    match scoped(env, 16, |env| call_static_if_present_inner(env, class, method, args)) {
        Ok(Some(v)) => Some(Ok(v)),
        Ok(None) => None,
        Err(e) => Some(Err(e)),
    }
}

fn call_static_if_present_inner(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    args: &[Value],
) -> Result<Option<Value>, String> {
    let arr = args_array(env, args)?;
    if !has_static_method_with_args(env, class, method, &arr)? {
        return Ok(None);
    }
    let cls = new_string(env, class)?;
    let name = new_string(env, method)?;
    let ret = call_bridge_ret(
        env,
        "callStaticRet",
        SIG_STATIC_RET,
        &[
            JValue::Object(&cls),
            JValue::Object(&name),
            JValue::Object(&arr),
        ],
        Ctx::Quad("invoke static method ", class, ".", method),
    )?;
    sync_args_back(env, &arr, args, method)?;
    let (kind, ret) = ret;
    Ok(Some(from_java_kind(env, kind, ret)?))
}

/// 判断某个 Java 类是否存在某个方法（用于 getMethod 校验）。
pub fn has_method(env: &mut JNIEnv, class: &str, method: &str) -> bool {
    let Some(c) = cache(env) else {
        return false;
    };
    if let Some(cached) = fact(&c, &format!("{class}\u{1}{method}")) {
        return cached;
    }
    let r = scoped(env, 4, |env| has_method_inner(env, class, method)).unwrap_or(false);
    remember(&c, &format!("{class}\u{1}{method}"), r);
    r
}

/// 读缓存的事实；缓存或锁不可用时返回 `None`。
fn fact(c: &Cache, key: &str) -> Option<bool> {
    c.facts.lock().ok()?.get(key).copied()
}

fn remember(c: &Cache, key: &str, v: bool) {
    if let Ok(mut facts) = c.facts.lock() {
        facts.insert(key.to_string(), v);
    }
}

/// 把脚本里的类型名转成 `FindClass` 接受的形式。
///
/// `FindClass` 遇到格式不合法的类名（如 `int[]`）不是抛异常，而是直接 abort 整个进程，
/// 所以转换不了的一律返回 `None`，由调用方改走 Kotlin 判断。
fn jni_class_name(name: &str) -> Option<String> {
    const OK: fn(char) -> bool = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '/' | '_' | '$');
    // `[Ljava/lang/String;` / `[[B` 形式的描述符。
    if name.starts_with('[') {
        let valid = name.ends_with(';')
            && name.chars().all(|c| OK(c) || c == ';' || c == '[');
        return valid.then(|| name.replace('.', "/"));
    }
    let (mut base, mut dims) = (name, 0usize);
    while let Some(rest) = base.strip_suffix("[]") {
        base = rest;
        dims += 1;
    }
    if base.is_empty() || dims > 255 {
        return None;
    }
    let body = match base {
        "boolean" => "Z".to_string(),
        "byte" => "B".to_string(),
        "char" => "C".to_string(),
        "short" => "S".to_string(),
        "int" => "I".to_string(),
        "long" => "J".to_string(),
        "float" => "F".to_string(),
        "double" => "D".to_string(),
        _ => {
            if !base.chars().all(OK) {
                return None;
            }
            // `FindClass` 只接受 `package/Class` 和 `[Lpackage/Class;` 两种写法，
            // 不带 `[` 的 `L...;` 描述符会被 CheckJNI 判为非法类名并 abort。
            if dims == 0 {
                base.replace('.', "/")
            } else {
                format!("L{};", base.replace('.', "/"))
            }
        }
    };
    // 裸基本类型名（`int`）不是 `FindClass` 能接受的写法。
    if dims == 0 && body.len() == 1 {
        return None;
    }
    Some(format!("{}{}", "[".repeat(dims), body))
}

/// 取类名的全局类引用（带缓存）；找不到时返回 `None`，异常已清。
fn class_ref(env: &mut JNIEnv, name: &str) -> Option<GlobalRef> {
    let c = cache(env)?;
    if let Some(hit) = c.classes.lock().ok()?.get(name) {
        return hit.clone();
    }
    let found = match jni_class_name(name).and_then(|jni| env.find_class(&jni).ok()) {
        Some(local) => env.new_global_ref(&local).ok(),
        None => {
            let _ = env.exception_clear();
            None
        }
    };
    if let Ok(mut classes) = c.classes.lock() {
        if classes.len() >= CLASS_CACHE_LIMIT && !classes.contains_key(name) {
            classes.clear();
        }
        classes.insert(name.to_string(), found.clone());
    }
    found
}

fn has_method_inner(env: &mut JNIEnv, class: &str, method: &str) -> Result<bool, String> {
    let cls = new_string(env, class)?;
    let name = new_string(env, method)?;
    let bridge = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(
        bridge,
        "hasMethod",
        SIG_HAS_METHOD,
        &[JValue::Object(&cls), JValue::Object(&name)],
    );
    let _ = take_exception_quiet(env, "hasMethod");
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
}

/// 判断某个 Java 类型是否是接口。
pub fn is_interface(env: &mut JNIEnv, class: &str) -> bool {
    let Some(c) = cache(env) else {
        return false;
    };
    if let Some(cached) = fact(&c, class) {
        return cached;
    }
    let r = scoped(env, 4, |env| is_interface_inner(env, class)).unwrap_or(false);
    remember(&c, class, r);
    r
}

fn is_interface_inner(env: &mut JNIEnv, class: &str) -> Result<bool, String> {
    let s = new_string(env, class)?;
    let cls = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(cls, "isInterface", SIG_IS_INTERFACE, &[JValue::Object(&s)]);
    let _ = take_exception_quiet(env, "isInterface");
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
}

/// 函数式接口唯一抽象方法的形参个数；不是函数式接口返回 -1。
///
/// 脚本 lambda 的参数一律按 Object 绑定，没有真实签名，只能靠这个数做
/// cast / instanceof 的兼容性判断（对标 bsh 的 `BshLambda.isAssignable`）。
/// 没有声明类型时，按 SAM 方法名和参数个数在常见函数式接口里找一个能适配的；找不到返回 None。
pub fn sam_interface_for(env: &mut JNIEnv, method: &str, arity: usize) -> Option<String> {
    scoped(env, 8, |env| sam_interface_for_inner(env, method, arity)).ok().flatten()
}

fn sam_interface_for_inner(env: &mut JNIEnv, method: &str, arity: usize) -> Result<Option<String>, String> {
    let m = new_string(env, method)?;
    let bridge = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(
        bridge,
        "samInterfaceFor",
        "(Ljava/lang/String;I)Ljava/lang/String;",
        &[JValue::Object(&m), JValue::Int(arity as i32)],
    );
    let _ = take_exception_quiet(env, "samInterfaceFor");
    match r {
        Ok(JValueOwned::Object(o)) if !o.is_null() => {
            let js = JString::from(o);
            Ok(Some(get_string(env, &js)?))
        }
        _ => Ok(None),
    }
}

pub fn functional_arity(env: &mut JNIEnv, class: &str) -> i32 {
    scoped(env, 4, |env| functional_arity_inner(env, class)).unwrap_or(-1)
}

fn functional_arity_inner(env: &mut JNIEnv, class: &str) -> Result<i32, String> {
    let s = new_string(env, class)?;
    let bridge = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(
        bridge,
        "functionalArity",
        SIG_FUNCTIONAL_ARITY,
        &[JValue::Object(&s)],
    );
    let _ = take_exception_quiet(env, "functionalArity");
    match r {
        Ok(JValueOwned::Int(i)) => Ok(i),
        _ => Ok(-1),
    }
}

/// 取 Java 类元数据：[修饰符, 父类全名(无则空串), 接口全名...]。
pub fn class_meta(env: &mut JNIEnv, class: &str) -> Option<Vec<String>> {
    scoped(env, 8, |env| class_meta_inner(env, class)).ok()
}

fn class_meta_inner(env: &mut JNIEnv, class: &str) -> Result<Vec<String>, String> {
    let s = new_string(env, class)?;
    let ret = call_bridge(
        env,
        "classMeta",
        SIG_CLASS_META,
        &[JValue::Object(&s)],
        "get class metadata",
    )?;
    read_string_array(env, ret)
}

/// 取 Java 方法元数据：[修饰符, 返回类型, 形参类型...]。
pub fn method_meta(env: &mut JNIEnv, class: &str, method: &str) -> Option<Vec<String>> {
    scoped(env, 8, |env| method_meta_inner(env, class, method)).ok()
}

fn method_meta_inner(env: &mut JNIEnv, class: &str, method: &str) -> Result<Vec<String>, String> {
    let c = new_string(env, class)?;
    let m = new_string(env, method)?;
    let ret = call_bridge(
        env,
        "methodMeta",
        SIG_METHOD_META,
        &[JValue::Object(&c), JValue::Object(&m)],
        "get method metadata",
    )?;
    read_string_array(env, ret)
}

/// 取一个 Java 类的 `Class` 对象。
pub fn class_object(env: &mut JNIEnv, class: &str) -> Result<Value, String> {
    scoped(env, 8, |env| class_object_inner(env, class))
}

/// 取 `synchronized` 要进入监视器的对象。
///
/// 只有持有真实 Java 对象引用（`Value::Obj`）或类字面量时才有跨线程共享的身份。
/// 字符串、装箱基本类型、脚本对象每次转换都会生成新对象，拿新对象当锁没有意义，
/// 因此返回 `None`：这类值只可能被脚本自己访问，而脚本执行本身由会话闸门串行化，
/// 互斥已经成立。
pub fn lock_monitor(env: &mut JNIEnv, v: &Value) -> Result<Option<GlobalRef>, String> {
    scoped(env, 8, |env| lock_monitor_inner(env, v))
}

fn lock_monitor_inner(env: &mut JNIEnv, v: &Value) -> Result<Option<GlobalRef>, String> {
    match v {
        Value::Obj(g) => Ok(Some(g.to_global(env)?)),
        Value::ClassRef(name) if !name.starts_with('@') => match class_object_inner(env, name) {
            Ok(Value::Obj(g)) => Ok(Some(g.to_global(env)?)),
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// 进入对象的 JVM 监视器，等待期间不占会话闸门。
///
/// 调用方此时握着闸门；若直接 `MonitorEnter`，一旦别的线程正持有这把锁并在块内
/// 阻塞调用（期间已让出闸门），本线程就会握着闸门卡在监视器上，对方醒来后
/// 永远等不到闸门。所以让出闸门 → 等监视器 → 取回闸门（与阻塞调用的让出方式
/// 一致，由宿主 `NativeBsh.releaseGate` / `reacquireGate` 完成）。
/// 监视器必须由本线程进入和退出（JNI 的配对要求），因此不能交给宿主代为加锁。
/// 返回 `Err` 只表示进入监视器失败；闸门取回失败不作为错误——此时监视器已经进入，
/// 若在此返回错误，调用方会跳过配对的退出，把锁永久留给别的线程等不到的状态。
pub fn enter_monitor(env: &mut JNIEnv, obj: &JObject) -> Result<(), String> {
    scoped(env, 4, |env| enter_monitor_inner(env, obj))
}

fn enter_monitor_inner(env: &mut JNIEnv, obj: &JObject) -> Result<(), String> {
    let cls = env
        .find_class("me/lengyu/rbsh/engine/NativeBsh")
        .map_err(|e| e.to_string())?;
    // `NativeBsh` 是 Kotlin object，闸门方法是单例上的实例方法，不是静态方法。
    let host = env
        .get_static_field(&cls, "INSTANCE", "Lme/lengyu/rbsh/engine/NativeBsh;")
        .map_err(|e| e.to_string())?
        .l()
        .map_err(|e| e.to_string())?;
    let hold = match env.call_method(&host, "releaseGate", "()I", &[]) {
        Ok(JValueOwned::Int(h)) => h,
        Ok(_) => 0,
        // 没让出就按原样进入，行为与改造前一致。
        Err(e) => {
            let _ = take_exception_quiet(env, "releaseGate");
            let _ = e;
            return monitor(env, obj, true);
        }
    };
    let entered = monitor(env, obj, true);
    let _ = env.call_method(&host, "reacquireGate", "(I)V", &[JValue::Int(hold)]);
    let _ = take_exception_quiet(env, "reacquireGate");
    entered
}

/// 进入 / 退出对象的 JVM 监视器。
///
/// jni 0.21 没有封装 `MonitorEnter` / `MonitorExit`，这里直接走函数表。
pub fn monitor(env: &mut JNIEnv, obj: &JObject, enter: bool) -> Result<(), String> {
    let raw = env.get_raw();
    let f = unsafe {
        if enter {
            (**raw).MonitorEnter
        } else {
            (**raw).MonitorExit
        }
    };
    let f = f.ok_or_else(|| "JNI monitor function unavailable".to_string())?;
    let rc = unsafe { f(raw, obj.as_raw()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "JNI Monitor{} failed (code {rc})",
            if enter { "Enter" } else { "Exit" }
        ))
    }
}

fn class_object_inner(env: &mut JNIEnv, class: &str) -> Result<Value, String> {
    let name = new_string(env, class)?;
    let ret = call_bridge(
        env,
        "classObject",
        SIG_CLASS_OBJECT,
        &[JValue::Object(&name)],
        Ctx::Pair("get the Class object of ", class),
    )?;
    from_java_inner(env, ret)
}

/// 用脚本 lambda 生成某个 Java 接口的代理对象（用于匿名内部类）。
pub fn make_proxy(
    env: &mut JNIEnv,
    session: i64,
    id: i64,
    class: &str,
) -> Result<Value, String> {
    scoped(env, 8, |env| make_proxy_inner(env, session, id, class))
}

fn make_proxy_inner(
    env: &mut JNIEnv,
    session: i64,
    id: i64,
    class: &str,
) -> Result<Value, String> {
    let proxy = make_proxy_raw(env, session, id, class)?;
    from_java_inner(env, proxy)
}

/// 只建代理对象（局部引用），不登记句柄表。
fn make_proxy_raw<'local>(
    env: &mut JNIEnv<'local>,
    session: i64,
    id: i64,
    class: &str,
) -> Result<JObject<'local>, String> {
    let name = new_string(env, class)?;
    call_bridge(
        env,
        "makeProxy",
        SIG_MAKE_PROXY,
        &[
            JValue::Long(session),
            JValue::Long(id),
            JValue::Object(&name),
        ],
        Ctx::Pair("create a proxy for ", class),
    )
}

/// 生成（或复用缓存的）父类子类并实例化。
///
/// `methods` 是要交给脚本闭包接管的方法名；`ctor_desc` 目前为空串（无参构造器转发）。
pub fn make_subclass(
    env: &mut JNIEnv,
    session: i64,
    parent: &str,
    ctor_desc: &str,
    methods: &[String],
    token: i64,
    args: &[Value],
) -> Result<Value, String> {
    scoped(env, 32, |env| {
        make_subclass_inner(env, session, parent, ctor_desc, methods, token, args)
    })
}

fn make_subclass_inner(
    env: &mut JNIEnv,
    session: i64,
    parent: &str,
    ctor_desc: &str,
    methods: &[String],
    token: i64,
    args: &[Value],
) -> Result<Value, String> {
    let parent_s = new_string(env, parent)?;
    let ctor_s = new_string(env, ctor_desc)?;
    let names = strings_array(env, methods)?;
    let supers = strings_array(env, &[])?;
    let arg_arr = args_array(env, args)?;
    let ret = call_bridge(
        env,
        "makeSubclass",
        SIG_MAKE_SUBCLASS,
        &[
            JValue::Long(session),
            JValue::Object(&parent_s),
            JValue::Object(&ctor_s),
            JValue::Object(&names),
            JValue::Object(&supers),
            JValue::Long(token),
            JValue::Object(&arg_arr),
        ],
        Ctx::Pair("create a subclass of ", parent),
    )?;
    from_java_inner(env, ret)
}

/// 父类是否 `final`（`final` 类不能作为匿名类的父类）。
pub fn is_final(env: &mut JNIEnv, class: &str) -> bool {
    scoped(env, 4, |env| is_final_inner(env, class)).unwrap_or(false)
}

fn is_final_inner(env: &mut JNIEnv, class: &str) -> Result<bool, String> {
    let s = new_string(env, class)?;
    let cls = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(cls, "isFinalClass", SIG_IS_FINAL, &[JValue::Object(&s)]);
    let _ = take_exception_quiet(env, "isFinalClass");
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
}

/// 判断值是否是某个类（或接口）的实例。
pub fn is_instance(env: &mut JNIEnv, v: &Value, class: &str) -> bool {
    scoped(env, 8, |env| is_instance_inner(env, v, class)).unwrap_or(false)
}

fn is_instance_inner(env: &mut JNIEnv, v: &Value, class: &str) -> Result<bool, String> {
    let obj = to_java(env, v)?;
    if obj.is_null() {
        return Ok(false);
    }
    // 热路径：类引用已缓存时直接走 JNI IsInstanceOf，
    // 省掉 find_class + 两次建字符串 + Kotlin 侧的 Class.forName。
    if let Some(cls) = class_ref(env, class) {
        if let Ok(b) = env.is_instance_of(&obj, &cls) {
            return Ok(b);
        }
        let _ = env.exception_clear();
    }
    let cls = new_string(env, class)?;
    let bridge = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(
        bridge,
        "isInstance",
        SIG_IS_INSTANCE,
        &[JValue::Object(&obj), JValue::Object(&cls)],
    );
    let _ = take_exception_quiet(env, "isInstance");
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
}

/// 调用宿主（Kotlin `BshHost`）的回调方法。
pub fn host_call(env: &mut JNIEnv, host: &GlobalRef, method: &str, text: &str) {
    // 回给宿主的文本只用于显示：孤立代理项的标记码点换成替换字符。
    let text_owned;
    let text = if text.chars().any(|c| crate::interp::in_reserved(c as u32)) {
        text_owned = crate::interp::display_text(text);
        &text_owned
    } else {
        text
    };
    let _ = scoped(env, 8, |env| host_call_inner(env, host, method, text));
}

fn host_call_inner(
    env: &mut JNIEnv,
    host: &GlobalRef,
    method: &str,
    text: &str,
) -> Result<(), String> {
    let s = new_string(env, text)?;
    let obj = global_obj(host);
    env.call_method(obj, method, "(Ljava/lang/String;)V", &[JValue::Object(&s)])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 把宿主回调里的异常清掉，避免污染后续调用。
pub fn clear_pending(env: &mut JNIEnv) {
    let _ = take_exception_quiet(env, "host callback");
}

// ---------------------------------------------------------------- 泛型签名

/// Java 侧返回的泛型签名（类型字符串由 JavaBridge 编码）。
#[derive(Clone, Debug)]
pub struct JavaSig {
    /// 方法返回类型；构造器为 None。
    pub ret: Option<String>,
    pub params: Vec<String>,
    /// 类型参数：名字 + 上界列表。
    pub type_params: Vec<(String, Vec<String>)>,
}

fn strings_array<'local>(
    env: &mut JNIEnv<'local>,
    items: &[String],
) -> Result<JObject<'local>, String> {
    let arr = env
        .new_object_array(items.len() as i32, "java/lang/String", JObject::null())
        .map_err(|e| e.to_string())?;
    for (i, s) in items.iter().enumerate() {
        let js = new_string(env, s)?;
        env.set_object_array_element(&arr, i as i32, &js)
            .map_err(|e| e.to_string())?;
    }
    Ok(arr.into())
}

fn read_string_array(env: &mut JNIEnv, obj: JObject) -> Result<Vec<String>, String> {
    if obj.is_null() {
        return Ok(Vec::new());
    }
    let arr: JObjectArray = unsafe { JObjectArray::from_raw(obj.as_raw()) };
    let len = env.get_array_length(&arr).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(len as usize);
    for i in 0..len {
        let el = env
            .get_object_array_element(&arr, i)
            .map_err(|e| e.to_string())?;
        if el.is_null() {
            out.push(String::new());
        } else {
            let js: JString = el.into();
            out.push(get_string(env, &js)?);
        }
    }
    Ok(out)
}

fn parse_tparam_entry(s: &str) -> (String, Vec<String>) {
    let s = s.strip_prefix("t:").unwrap_or(s);
    let (name, bounds) = match s.split_once('|') {
        Some((n, b)) => (n, b),
        None => (s, ""),
    };
    let bounds = if bounds.is_empty() {
        Vec::new()
    } else {
        bounds.split('&').map(|b| b.to_string()).collect()
    };
    (name.to_string(), bounds)
}

/// 读取 Java 类的类型参数。
pub fn type_params(env: &mut JNIEnv, class: &str) -> Vec<(String, Vec<String>)> {
    scoped(env, 8, |env| type_params_inner(env, class)).unwrap_or_default()
}

fn type_params_inner(env: &mut JNIEnv, class: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let cls = new_string(env, class)?;
    let ret = call_bridge(
        env,
        "typeParams",
        SIG_TYPE_PARAMS,
        &[JValue::Object(&cls)],
        "read type parameters",
    )?;
    let items = read_string_array(env, ret)?;
    Ok(items.iter().map(|s| parse_tparam_entry(s)).collect())
}

/// 读取 Java 方法/构造器的泛型签名；arg_types 中的空串表示类型未知。
pub fn generic_method(
    env: &mut JNIEnv,
    class: &str,
    name: &str,
    arg_types: &[Option<String>],
) -> Option<JavaSig> {
    scoped(env, 8, |env| {
        generic_method_inner(env, class, name, arg_types)
    })
    .ok()
    .flatten()
}

fn generic_method_inner(
    env: &mut JNIEnv,
    class: &str,
    name: &str,
    arg_types: &[Option<String>],
) -> Result<Option<JavaSig>, String> {
    let cls = new_string(env, class)?;
    let meth = new_string(env, name)?;
    let texts: Vec<String> = arg_types
        .iter()
        .map(|a| a.clone().unwrap_or_default())
        .collect();
    let args = strings_array(env, &texts)?;
    let ret = call_bridge(
        env,
        "genericMethod",
        SIG_GENERIC_METHOD,
        &[
            JValue::Object(&cls),
            JValue::Object(&meth),
            JValue::Object(&args),
        ],
        "read method generic signature",
    )?;
    let items = read_string_array(env, ret)?;
    Ok(Some(parse_sig(&items)))
}

pub fn generic_ctor(
    env: &mut JNIEnv,
    class: &str,
    arg_types: &[Option<String>],
) -> Option<JavaSig> {
    scoped(env, 8, |env| generic_ctor_inner(env, class, arg_types))
        .ok()
        .flatten()
}

fn generic_ctor_inner(
    env: &mut JNIEnv,
    class: &str,
    arg_types: &[Option<String>],
) -> Result<Option<JavaSig>, String> {
    let cls = new_string(env, class)?;
    let texts: Vec<String> = arg_types
        .iter()
        .map(|a| a.clone().unwrap_or_default())
        .collect();
    let args = strings_array(env, &texts)?;
    let ret = call_bridge(
        env,
        "genericConstructor",
        SIG_GENERIC_CTOR,
        &[JValue::Object(&cls), JValue::Object(&args)],
        "read constructor generic signature",
    )?;
    let items = read_string_array(env, ret)?;
    Ok(Some(parse_sig(&items)))
}

fn parse_sig(items: &[String]) -> JavaSig {
    let mut sig = JavaSig {
        ret: None,
        params: Vec::new(),
        type_params: Vec::new(),
    };
    for item in items {
        if let Some(r) = item.strip_prefix("r:") {
            sig.ret = Some(r.to_string());
        } else if let Some(p) = item.strip_prefix("p:") {
            sig.params.push(p.to_string());
        } else if !item.is_empty() {
            sig.type_params.push(parse_tparam_entry(item));
        }
    }
    sig
}

/// 读取字段的泛型类型。
pub fn generic_field(env: &mut JNIEnv, class: &str, name: &str) -> Option<String> {
    scoped(env, 6, |env| generic_field_inner(env, class, name))
        .ok()
        .flatten()
}

fn generic_field_inner(env: &mut JNIEnv, class: &str, name: &str) -> Result<Option<String>, String> {
    let cls = new_string(env, class)?;
    let field = new_string(env, name)?;
    let ret = call_bridge(
        env,
        "genericField",
        SIG_GENERIC_FIELD,
        &[JValue::Object(&cls), JValue::Object(&field)],
        "read field generic type",
    )?;
    if ret.is_null() {
        return Ok(None);
    }
    let js: JString = ret.into();
    Ok(Some(get_string(env, &js)?))
}

/// `to.isAssignableFrom(from)`；无法解析时返回 None。
pub fn is_assignable(env: &mut JNIEnv, from: &str, to: &str) -> Option<bool> {
    let Some(c) = cache(env) else {
        return None;
    };
    let key = format!("{from}\u{1}{to}");
    if let Some(cached) = fact(&c, &key) {
        return Some(cached);
    }
    let r = scoped(env, 4, |env| is_assignable_inner(env, from, to))
        .ok()
        .flatten();
    if let Some(v) = r {
        remember(&c, &key, v);
    }
    r
}

fn is_assignable_inner(env: &mut JNIEnv, from: &str, to: &str) -> Result<Option<bool>, String> {
    let f = new_string(env, from)?;
    let t = new_string(env, to)?;
    let cls = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let out = match env.call_static_method(
        cls,
        "isAssignable",
        SIG_IS_ASSIGNABLE,
        &[JValue::Object(&f), JValue::Object(&t)],
    ) {
        Ok(JValueOwned::Bool(b)) => Some(b != 0),
        _ => None,
    };
    let _ = take_exception_quiet(env, "isAssignable");
    Ok(out)
}

/// 求 `from` 作为 `target` 超类型时的完整泛型形式（编码字符串）。
pub fn supertype_of(env: &mut JNIEnv, from: &str, target: &str) -> Option<String> {
    scoped(env, 6, |env| supertype_of_inner(env, from, target))
        .ok()
        .flatten()
}

fn supertype_of_inner(
    env: &mut JNIEnv,
    from: &str,
    target: &str,
) -> Result<Option<String>, String> {
    let f = new_string(env, from)?;
    let t = new_string(env, target)?;
    let ret = call_bridge(
        env,
        "supertypeOf",
        SIG_SUPERTYPE,
        &[JValue::Object(&f), JValue::Object(&t)],
        "find generic supertype",
    )?;
    if ret.is_null() {
        return Ok(None);
    }
    let js: JString = ret.into();
    Ok(Some(get_string(env, &js)?))
}
