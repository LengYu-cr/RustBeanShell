//! Java 互操作。
//!
//! 复杂的反射逻辑（重载匹配、类解析、装箱拆箱）放在 Kotlin 侧的
//! `me.lengyu.rbsh.engine.JavaBridge` 中，Rust 只做固定的静态调用，
//! 避免在这里解析 Java 方法签名。

use jni::objects::{
    GlobalRef, JBooleanArray, JByteArray, JCharArray, JDoubleArray, JFloatArray, JIntArray,
    JLongArray, JMethodID, JObject, JObjectArray, JShortArray, JStaticMethodID, JString, JValue,
    JValueOwned,
};
use jni::signature::{Primitive, ReturnType};
use jni::sys::jvalue;
use jni::JNIEnv;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

use crate::interp::{infer_elem, ArrayVal, Value};

thread_local! {
    /// 当前线程正在执行的会话句柄，用于给 Java 侧创建 lambda 标记对象。
    static CURRENT_SESSION: Cell<i64> = const { Cell::new(0) };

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
}

/// 注册一个方法引用，返回其负 id（`-1` 表示第 0 条）。
pub fn register_method_ref(target: Value, name: String) -> i64 {
    with_registry(|r| {
        r.method_refs.push((SharedValue(target), name));
        -(r.method_refs.len() as i64)
    })
}

/// 按负 id 取回方法引用。
pub fn method_ref_by_id(id: i64) -> Option<(Value, String)> {
    if id >= 0 {
        return None;
    }
    with_registry(|r| {
        r.method_refs
            .get((-id - 1) as usize)
            .map(|(t, n)| (t.0.clone(), n.clone()))
    })
}

/// 清空方法引用注册表（每次执行脚本前调用）。
pub fn clear_method_refs() {
    with_registry(|r| r.method_refs.clear());
}

/// 指针低 48 位掩码：Android 堆指针可能带 MTE/TBI 高位标签，
/// 直接转 i64 会变成负数，与「方法引用用负 id」的约定冲突。
const ADDR_MASK: usize = 0x0000_FFFF_FFFF_FFFF;

/// 脚本 lambda 的 id：闭包指针去掉高位标签，保证非负。
pub fn lambda_id(c: &Rc<crate::interp::Closure>) -> i64 {
    (Rc::as_ptr(c) as usize & ADDR_MASK) as i64
}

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

/// 清空脚本实例注册表（每次执行脚本前调用）。
pub fn clear_script_objects() {
    with_registry(|r| r.objects.clear());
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
pub fn keep_throwable(v: &Value) {
    if let Value::Obj(g) = v {
        LAST_THROWABLE.with(|c| *c.borrow_mut() = Some(g.clone()));
    }
}

/// 放回一个之前取出的异常对象（资源关闭时恢复 body 的异常）。
pub fn put_throwable(g: GlobalRef) {
    LAST_THROWABLE.with(|c| *c.borrow_mut() = Some(g));
}

pub fn set_current_session(h: i64) {
    CURRENT_SESSION.with(|c| c.set(h));
}

pub fn current_session() -> i64 {
    CURRENT_SESSION.with(|c| c.get())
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
const SIG_MAKE_PROXY: &str = "(JJLjava/lang/String;)Ljava/lang/Object;";
const SIG_TYPE_TAG: &str = "(Ljava/lang/Object;)I";
const SIG_CLASS_META: &str = "(Ljava/lang/String;)[Ljava/lang/String;";
const SIG_METHOD_META: &str = "(Ljava/lang/String;Ljava/lang/String;)[Ljava/lang/String;";

/// `intValue()` 的返回类型，拆箱时反复用到。
const INT: ReturnType = ReturnType::Primitive(Primitive::Int);

/// 把 GlobalRef 转成当前栈帧可用的 JObject。
fn global_obj<'local>(g: &GlobalRef) -> JObject<'local> {
    unsafe { JObject::from_raw(g.as_obj().as_raw()) }
}

fn new_string<'local>(env: &mut JNIEnv<'local>, s: &str) -> Result<JString<'local>, String> {
    env.new_string(s).map_err(|e| e.to_string())
}

fn get_string(env: &mut JNIEnv, s: &JString) -> Result<String, String> {
    // 必须走 String::from(JavaStr)：GetStringUTFChars 返回的是 Java 的 Modified UTF-8，
    // 非 BMP 字符（emoji、𝓛𝓾𝓶𝓲𝓷𝓪𝓷𝓬𝓮 这类数学字母）会被拆成两个 UTF-16 代理项，
    // 每个编码成 3 字节非法 UTF-8。CStr::to_string_lossy 会把这些字节逐个替换成 U+FFFD，
    // 于是同一个昵称变成一串 "�"；String::from 内部用 CESU-8 解码，能正确还原。
    env.get_string(s)
        .map(String::from)
        .map_err(|e| e.to_string())
}

/// 取出挂起的 Java 异常并清空，返回其描述（同时保留异常对象）。
fn take_exception(env: &mut JNIEnv, ctx: &str) -> Option<String> {
    take_exception_impl(env, ctx, true)
}

/// 取出挂起的 Java 异常但丢弃对象（内部探测用，避免污染 catch 绑定）。
fn take_exception_quiet(env: &mut JNIEnv, ctx: &str) -> Option<String> {
    take_exception_impl(env, ctx, false)
}

fn take_exception_impl(env: &mut JNIEnv, ctx: &str, keep: bool) -> Option<String> {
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

fn call_to_string(env: &mut JNIEnv, obj: &JObject) -> Option<String> {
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

/// 数值装箱用的包装类：类引用 + 构造器 + 拆箱方法。
struct Wrapper {
    cls: GlobalRef,
    ctor: JMethodID,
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
}

static CACHE: OnceLock<Cache> = OnceLock::new();

fn wrapper(env: &mut JNIEnv, class: &str, ctor: &str, name: &str, sig: &str) -> Option<Wrapper> {
    let cls = match env.find_class(class) {
        Ok(c) => c,
        Err(_) => {
            let _ = env.exception_clear();
            return None;
        }
    };
    let ctor = env.get_method_id(&cls, "<init>", ctor).ok()?;
    let value = env.get_method_id(&cls, name, sig).ok()?;
    let cls = env.new_global_ref(&cls).ok()?;
    Some(Wrapper { cls, ctor, value })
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
        boolean: wrapper(env, "java/lang/Boolean", "(Z)V", "booleanValue", "()Z"),
        int: wrapper(env, "java/lang/Integer", "(I)V", "intValue", "()I"),
        long: wrapper(env, "java/lang/Long", "(J)V", "longValue", "()J"),
        double: wrapper(env, "java/lang/Double", "(D)V", "doubleValue", "()D"),
        float: wrapper(env, "java/lang/Float", "(F)V", "floatValue", "()F"),
        char: wrapper(env, "java/lang/Character", "(C)V", "charValue", "()C"),
        byte: wrapper(env, "java/lang/Byte", "(B)V", "intValue", "()I"),
        short: wrapper(env, "java/lang/Short", "(S)V", "intValue", "()I"),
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
}

fn wrapper_of(c: &Cache, k: Boxed) -> Option<&Wrapper> {
    match k {
        Boxed::Bool => c.boolean.as_ref(),
        Boxed::Int => c.int.as_ref(),
        Boxed::Long => c.long.as_ref(),
        Boxed::Double => c.double.as_ref(),
        Boxed::Float => c.float.as_ref(),
        Boxed::Char => c.char.as_ref(),
    }
}

/// 把基本类型装箱成包装类对象。
fn box_prim<'local>(
    env: &mut JNIEnv<'local>,
    k: Boxed,
    arg: JValue,
) -> Result<JObject<'local>, String> {
    match cache(env).and_then(|c| wrapper_of(c, k)) {
        Some(w) => {
            let raw = [arg.as_jni()];
            unsafe { env.new_object_unchecked(&w.cls, w.ctor, &raw) }.map_err(|e| e.to_string())
        }
        None => {
            // 缓存没建立起来（极端情况）时退回按名字查找
            let (class, sig) = match k {
                Boxed::Bool => ("java/lang/Boolean", "(Z)V"),
                Boxed::Int => ("java/lang/Integer", "(I)V"),
                Boxed::Long => ("java/lang/Long", "(J)V"),
                Boxed::Double => ("java/lang/Double", "(D)V"),
                Boxed::Float => ("java/lang/Float", "(F)V"),
                Boxed::Char => ("java/lang/Character", "(C)V"),
            };
            let cls = env.find_class(class).map_err(|e| e.to_string())?;
            env.new_object(&cls, sig, &[arg]).map_err(|e| e.to_string())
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

/// 把解释器的值装箱成一个 Java 对象（用于 Object[] 实参）。
pub fn to_java<'local>(env: &mut JNIEnv<'local>, v: &Value) -> Result<JObject<'local>, String> {
    match v {
        Value::Null => Ok(JObject::null()),
        Value::Bool(b) => box_prim(env, Boxed::Bool, JValue::Bool(*b as u8)),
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
        Value::Char(c) => box_prim(env, Boxed::Char, JValue::Char(*c as u16)),
        Value::Obj(g) => Ok(global_obj(g)),
        // 脚本 lambda 转成 Java 侧标记对象，由 JavaBridge 在需要时生成接口代理
        Value::Lambda(c) => {
            let id = lambda_id(c);
            lambda_handle(env, current_session(), id)
        }
        // 方法引用同样转成标记对象，用负 id 区分
        Value::MethodRef(target, name) => {
            let id = register_method_ref((**target).clone(), name.clone());
            lambda_handle(env, current_session(), id)
        }
        // Class 字面量尽量还原成真实的 java.lang.Class，避免 Java 侧收到 null
        // （如 Array.newInstance(int.class, n) 内部会调用 componentType.isPrimitive()）。
        // 脚本内部类型没有对应实体，方法占位符也不是真实 Class，仍返回 null。
        Value::ClassRef(name) => {
            if name.starts_with("@method:") {
                return Ok(JObject::null());
            }
            Ok(match class_object_inner(env, name) {
                Ok(Value::Obj(g)) => global_obj(&g),
                _ => JObject::null(),
            })
        }
        // 脚本实例转成 Java 侧标记对象，从 Java 容器取回时能还原成原实例
        Value::ScriptObj(rc) => {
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
                    let vals: Vec<i8> = items.iter().map(|v| num_i64(v) as i8).collect();
                    let arr = env.new_byte_array(n).map_err(|e| e.to_string())?;
                    env.set_byte_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("short") => {
                    let vals: Vec<i16> = items.iter().map(|v| num_i64(v) as i16).collect();
                    let arr = env.new_short_array(n).map_err(|e| e.to_string())?;
                    env.set_short_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("int") => {
                    let vals: Vec<i32> = items.iter().map(|v| num_i64(v) as i32).collect();
                    let arr = env.new_int_array(n).map_err(|e| e.to_string())?;
                    env.set_int_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("long") => {
                    let vals: Vec<i64> = items.iter().map(num_i64).collect();
                    let arr = env.new_long_array(n).map_err(|e| e.to_string())?;
                    env.set_long_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("float") => {
                    let vals: Vec<f32> = items.iter().map(|v| num_f64(v) as f32).collect();
                    let arr = env.new_float_array(n).map_err(|e| e.to_string())?;
                    env.set_float_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("double") => {
                    let vals: Vec<f64> = items.iter().map(num_f64).collect();
                    let arr = env.new_double_array(n).map_err(|e| e.to_string())?;
                    env.set_double_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("boolean") => {
                    let vals: Vec<u8> = items
                        .iter()
                        .map(|v| match v {
                            Value::Bool(b) => *b as u8,
                            other => (num_i64(other) != 0) as u8,
                        })
                        .collect();
                    let arr = env.new_boolean_array(n).map_err(|e| e.to_string())?;
                    env.set_boolean_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                Some("char") => {
                    let vals: Vec<u16> = items
                        .iter()
                        .map(|v| match v {
                            Value::Char(c) => *c as u16,
                            other => num_i64(other) as u16,
                        })
                        .collect();
                    let arr = env.new_char_array(n).map_err(|e| e.to_string())?;
                    env.set_char_array_region(&arr, 0, &vals)
                        .map_err(|e| e.to_string())?;
                    Ok(arr.into())
                }
                _ => {
                    let arr = env
                        .new_object_array(n, "java/lang/Object", JObject::null())
                        .map_err(|e| e.to_string())?;
                    for (i, item) in items.iter().enumerate() {
                        let obj = to_java(env, item)?;
                        env.set_object_array_element(&arr, i as i32, &obj)
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(arr.into())
                }
            }
        }
    }
}

fn num_i64(v: &Value) -> i64 {
    match v {
        Value::Int(i) | Value::Long(i) => *i,
        Value::Float32(f) => *f as i64,
        Value::Float(f) => *f as i64,
        Value::Char(c) => *c as i64,
        Value::Bool(b) => *b as i64,
        _ => 0,
    }
}

fn num_f64(v: &Value) -> f64 {
    match v {
        Value::Int(i) | Value::Long(i) => *i as f64,
        Value::Float32(f) => *f as f64,
        Value::Float(f) => *f,
        Value::Char(c) => *c as u32 as f64,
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

fn call_bridge<'local>(
    env: &mut JNIEnv<'local>,
    method: &str,
    sig: &str,
    args: &[JValue],
    ctx: &str,
) -> Result<JObject<'local>, String> {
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
fn call_bridge_bool(
    env: &mut JNIEnv,
    method: &str,
    sig: &str,
    args: &[JValue],
    ctx: &str,
) -> Result<bool, String> {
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
        Ok(1) => Kind::Array,
        Ok(2) => Kind::Str,
        Ok(3) => Kind::Int,
        Ok(4) => Kind::Long,
        // Byte / Short 要各自用本类的 intValue，不能共用 Integer 的 ID
        Ok(11) => Kind::Byte,
        Ok(12) => Kind::Short,
        Ok(5) => Kind::Double,
        Ok(6) => Kind::Float,
        Ok(7) => Kind::Bool,
        Ok(8) => Kind::Char,
        Ok(9) => Kind::Script,
        Ok(0) => Kind::Null,
        _ => Kind::Other,
    }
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
            Some(buf.into_iter().map(|v| Value::Int(v as i64)).collect())
        }
        "short" => {
            let arr = unsafe { JShortArray::from_raw(obj.as_raw()) };
            let len = env.get_array_length(&arr).ok()? as usize;
            let mut buf = vec![0i16; len];
            env.get_short_array_region(&arr, 0, &mut buf).ok()?;
            Some(buf.into_iter().map(|v| Value::Int(v as i64)).collect())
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
            let mut out = Vec::with_capacity(len);
            for c in buf {
                match char::from_u32(c as u32) {
                    Some(ch) => out.push(Value::Char(ch)),
                    None => return None,
                }
            }
            Some(out)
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
            |b: i8| Value::Int(b as i64)
        ),
        "short" => sync!(
            i16,
            JShortArray,
            get_short_array_region,
            |v: &Value| num_i64(v) as i16,
            |b: i16| Value::Int(b as i64)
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
            // 孤立代理项转不成 Rust char：这种数组整体交回 boxArray，
            // 否则会被写成 '\0'，把原值改坏。
            if buf[at..n]
                .iter()
                .any(|c| char::from_u32(*c as u32).is_none())
            {
                return false;
            }
            for j in at..n {
                items[j] = Value::Char(char::from_u32(buf[j] as u32).unwrap_or('\0'));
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
    match object_kind(env, &obj) {
        Kind::Null => Ok(Value::Null),
        // Java 数组（含基本类型数组）先由 bridge 装箱成 Object[]，再逐元素递归转换
        Kind::Array => {
            // 组件类型先于装箱读出：`byte[]` 装箱后元素变成 Integer，
            // 靠值推断只会得到 int[]，回传时无法匹配 byte[] 形参。
            let comp = array_component_name(env, &obj);
            // 基本类型数组整块拷贝：逐元素装箱要几万次 JNI 往返，
            // 图片这类几十 KB 的 byte[] 会把会话闸门长时间占死。
            if let Some(name) = comp.as_deref() {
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
            let mut items = Vec::with_capacity(len as usize);
            for i in 0..len {
                let el = env
                    .get_object_array_element(&arr, i)
                    .map_err(|e| e.to_string())?;
                // 已经在局部引用帧内，直接递归转换，避免重复开帧
                items.push(from_java_inner(env, el)?);
            }
            let arr_val = ArrayVal::new(items);
            if let Some(elem) = comp.or_else(|| infer_elem(&arr_val.borrow())) {
                arr_val.set_elem(&elem);
            }
            Ok(Value::Array(arr_val))
        }
        Kind::Str => {
            let js: JString = obj.into();
            Ok(Value::Str(get_string(env, &js)?))
        }
        Kind::Int => match unbox(env, &obj, |c| c.int.as_ref(), INT) {
            Some(JValueOwned::Int(i)) => Ok(Value::Int(i as i64)),
            _ => as_object(env, &obj),
        },
        Kind::Byte => match unbox(env, &obj, |c| c.byte.as_ref(), INT) {
            Some(JValueOwned::Int(i)) => Ok(Value::Int(i as i64)),
            _ => as_object(env, &obj),
        },
        Kind::Short => match unbox(env, &obj, |c| c.short.as_ref(), INT) {
            Some(JValueOwned::Int(i)) => Ok(Value::Int(i as i64)),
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
            Some(JValueOwned::Char(c)) => match char::from_u32(c as u32) {
                Some(ch) => Ok(Value::Char(ch)),
                None => as_object(env, &obj),
            },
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
        Kind::Other => as_object(env, &obj),
    }
}

fn as_object(env: &mut JNIEnv, obj: &JObject) -> Result<Value, String> {
    let g = env
        .new_global_ref(obj)
        .map_err(|e| format!("failed to retain the Java reference: {e}"))?;
    Ok(Value::Obj(g))
}

pub fn new_instance(env: &mut JNIEnv, class: &str, args: &[Value]) -> Result<Value, String> {
    scoped(env, 16, |env| new_instance_inner(env, class, args))
}

fn new_instance_inner(env: &mut JNIEnv, class: &str, args: &[Value]) -> Result<Value, String> {
    let name = new_string(env, class)?;
    let arr = args_array(env, args)?;
    let ret = call_bridge(
        env,
        "newInstance",
        SIG_NEW,
        &[JValue::Object(&name), JValue::Object(&arr)],
        &format!("new {class}"),
    )?;
    from_java_inner(env, ret)
}

/// Java 侧可能原地修改传入的数组（如 `SecureRandom.nextBytes`），
/// 调用结束后把实参数组里的元素同步回脚本数组。
fn sync_args_back(env: &mut JNIEnv, args_obj: &JObject, args: &[Value]) {
    if !args.iter().any(|a| matches!(a, Value::Array(_))) {
        return;
    }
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
            for j in 0..len {
                let e = env
                    .get_object_array_element(&boxed, j)
                    .map_err(|err| err.to_string())?;
                out.push(from_java_inner(env, e)?);
            }
            Ok(out)
        })();
        if let Ok(vals) = read {
            let mut items = items.borrow_mut();
            // 直接移动元素，避免逐个 clone 一份新的 Value
            for (slot, v) in items.iter_mut().zip(vals) {
                *slot = v;
            }
        }
    }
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
    let obj = to_java(env, target)?;
    let name = new_string(env, method)?;
    let arr = args_array(env, args)?;
    let ret = call_bridge(
        env,
        "invoke",
        SIG_INVOKE,
        &[
            JValue::Object(&obj),
            JValue::Object(&name),
            JValue::Object(&arr),
        ],
        &format!("invoke {method}"),
    )?;
    sync_args_back(env, &arr, args);
    // builder 链（`sb.append(x).append(y)`）每次都返回 this：直接复用原来的
    // GlobalRef，省掉一次 NewGlobalRef + DeleteGlobalRef 和全局引用表的增删。
    if matches!(target, Value::Obj(_)) && env.is_same_object(&obj, &ret).unwrap_or(false) {
        return Ok(target.clone());
    }
    from_java_inner(env, ret)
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
        Some(Value::Int(i)) => *i,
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
        Value::Int(i) | Value::Long(i) => *i,
        Value::Float(f) => *f as i64,
        Value::Float32(f) => *f as i64,
        Value::Char(c) => *c as i64,
        Value::Bool(b) => *b as i64,
        _ => 0,
    };
    match method {
        "getInt" => Value::Int(as_i as i32 as i64),
        "getShort" => Value::Int(as_i as i16 as i64),
        "getByte" => Value::Int(as_i as i8 as i64),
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
            Value::Int(i) => *i != 0,
            _ => false,
        }),
        "getChar" => Value::Char(char::from_u32((as_i & 0xFFFF) as u32).unwrap_or('\0')),
        _ => v.clone(),
    }
}

fn as_long(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) | Value::Long(i) => Some(*i),
        Value::Char(c) => Some(*c as i64),
        _ => None,
    }
}

fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::Char(c) => Some(*c as i64),
        _ => None,
    }
}

/// 少数高频静态方法的快路径。
///
/// 普通静态调用要走 Kotlin 反射（解析类、匹配重载、装箱、`Method.invoke`），
/// 实测每次约 20µs；哈希、PoW 这类在循环里反复调用位运算方法的脚本，
/// 开销几乎全部耗在这条链路上。纯数值、语义完全确定的方法在这里直接算，
/// 实参类型或个数不匹配时返回 None，退回反射路径以保证报错行为不变。
fn builtin_static(class: &str, method: &str, args: &[Value]) -> Option<Value> {
    let simple = class.rsplit('.').next().unwrap_or(class);
    match (simple, method) {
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
            Value::Int(i) => Value::Int((*i as i32).wrapping_abs() as i64),
            Value::Long(i) => Value::Long(i.wrapping_abs()),
            Value::Char(c) => Value::Int(*c as i64),
            Value::Float32(f) => Value::Float32(f.abs()),
            Value::Float(f) => Value::Float(f.abs()),
            _ => return None,
        }),
        // 浮点不在此处理：NaN 与 -0.0 的比较语义容易与 JVM 实现分叉。
        ("Math", "min") | ("Math", "max") | ("StrictMath", "min") | ("StrictMath", "max") => {
            let a = args.first()?;
            let b = args.get(1)?;
            let pick = |x: i64, y: i64| {
                if (method == "min") == (x <= y) {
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

pub fn call_static(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    if let Some(v) = builtin_static(class, method, args) {
        return Ok(v);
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
    let ret = call_bridge(
        env,
        "callStatic",
        SIG_STATIC,
        &[
            JValue::Object(&cls),
            JValue::Object(&name),
            JValue::Object(&arr),
        ],
        &format!("invoke static method {class}.{method}"),
    )?;
    sync_args_back(env, &arr, args);
    from_java_inner(env, ret)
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
    let ret = call_bridge(
        env,
        "getStaticField",
        SIG_STATIC_FIELD,
        &[JValue::Object(&cls), JValue::Object(&field)],
        &format!("read static field {class}.{name}"),
    )?;
    from_java_inner(env, ret)
}

pub fn get_field(env: &mut JNIEnv, target: &Value, name: &str) -> Result<Value, String> {
    scoped(env, 8, |env| get_field_inner(env, target, name))
}

fn get_field_inner(env: &mut JNIEnv, target: &Value, name: &str) -> Result<Value, String> {
    let obj = to_java(env, target)?;
    let field = new_string(env, name)?;
    let ret = call_bridge(
        env,
        "getField",
        SIG_FIELD,
        &[JValue::Object(&obj), JValue::Object(&field)],
        &format!("read field {name}"),
    )?;
    from_java_inner(env, ret)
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
    for i in 0..len {
        let el = env
            .get_object_array_element(&arr, i)
            .map_err(|e| e.to_string())?;
        items.push(from_java_inner(env, el)?);
    }
    Ok(items)
}

/// 判断两个 Java 引用是否指向同一个对象（bsh 的 `==` 语义）。
pub fn same_object(env: &JNIEnv, a: &GlobalRef, b: &GlobalRef) -> bool {
    env.is_same_object(a.as_obj(), b.as_obj()).unwrap_or(false)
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
        &format!("write field {name}"),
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
        &format!("write static field {class}.{name}"),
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

/// 判断某个 Java 类是否有匹配实参的静态方法。
pub fn has_static_method(env: &mut JNIEnv, class: &str, method: &str, args: &[Value]) -> bool {
    scoped(env, 8, |env| has_static_method_inner(env, class, method, args)).unwrap_or(false)
}

fn has_static_method_inner(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    args: &[Value],
) -> Result<bool, String> {
    let cls = new_string(env, class)?;
    let name = new_string(env, method)?;
    let arr = args_array(env, args)?;
    call_bridge_bool(
        env,
        "hasStaticMethod",
        SIG_HAS_STATIC,
        &[
            JValue::Object(&cls),
            JValue::Object(&name),
            JValue::Object(&arr),
        ],
        "hasStaticMethod",
    )
}

/// 判断某个 Java 类是否存在某个方法（用于 getMethod 校验）。
pub fn has_method(env: &mut JNIEnv, class: &str, method: &str) -> bool {
    scoped(env, 4, |env| has_method_inner(env, class, method)).unwrap_or(false)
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
    scoped(env, 4, |env| is_interface_inner(env, class)).unwrap_or(false)
}

fn is_interface_inner(env: &mut JNIEnv, class: &str) -> Result<bool, String> {
    let s = new_string(env, class)?;
    let cls = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(cls, "isInterface", SIG_IS_INTERFACE, &[JValue::Object(&s)]);
    let _ = take_exception_quiet(env, "isInterface");
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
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

fn class_object_inner(env: &mut JNIEnv, class: &str) -> Result<Value, String> {
    let name = new_string(env, class)?;
    let ret = call_bridge(
        env,
        "classObject",
        SIG_CLASS_OBJECT,
        &[JValue::Object(&name)],
        &format!("get the Class object of {class}"),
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
    let name = new_string(env, class)?;
    let ret = call_bridge(
        env,
        "makeProxy",
        SIG_MAKE_PROXY,
        &[
            JValue::Long(session),
            JValue::Long(id),
            JValue::Object(&name),
        ],
        &format!("create a proxy for {class}"),
    )?;
    from_java_inner(env, ret)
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
    let cls = match new_string(env, class) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let ret = match call_bridge(
        env,
        "typeParams",
        SIG_TYPE_PARAMS,
        &[JValue::Object(&cls)],
        "read type parameters",
    ) {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    match read_string_array(env, ret) {
        Ok(items) => items.iter().map(|s| parse_tparam_entry(s)).collect(),
        Err(_) => Vec::new(),
    }
}

/// 读取 Java 方法/构造器的泛型签名；arg_types 中的空串表示类型未知。
pub fn generic_method(
    env: &mut JNIEnv,
    class: &str,
    name: &str,
    arg_types: &[Option<String>],
) -> Option<JavaSig> {
    let cls = new_string(env, class).ok()?;
    let meth = new_string(env, name).ok()?;
    let texts: Vec<String> = arg_types
        .iter()
        .map(|a| a.clone().unwrap_or_default())
        .collect();
    let args = strings_array(env, &texts).ok()?;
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
    )
    .ok()?;
    let items = read_string_array(env, ret).ok()?;
    Some(parse_sig(&items))
}

pub fn generic_ctor(
    env: &mut JNIEnv,
    class: &str,
    arg_types: &[Option<String>],
) -> Option<JavaSig> {
    let cls = new_string(env, class).ok()?;
    let texts: Vec<String> = arg_types
        .iter()
        .map(|a| a.clone().unwrap_or_default())
        .collect();
    let args = strings_array(env, &texts).ok()?;
    let ret = call_bridge(
        env,
        "genericConstructor",
        SIG_GENERIC_CTOR,
        &[JValue::Object(&cls), JValue::Object(&args)],
        "read constructor generic signature",
    )
    .ok()?;
    let items = read_string_array(env, ret).ok()?;
    Some(parse_sig(&items))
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
    let cls = new_string(env, class).ok()?;
    let field = new_string(env, name).ok()?;
    let ret = call_bridge(
        env,
        "genericField",
        SIG_GENERIC_FIELD,
        &[JValue::Object(&cls), JValue::Object(&field)],
        "read field generic type",
    )
    .ok()?;
    if ret.is_null() {
        return None;
    }
    let js: JString = ret.into();
    get_string(env, &js).ok()
}

/// `to.isAssignableFrom(from)`；无法解析时返回 None。
pub fn is_assignable(env: &mut JNIEnv, from: &str, to: &str) -> Option<bool> {
    let f = new_string(env, from).ok()?;
    let t = new_string(env, to).ok()?;
    let cls = env.find_class(BRIDGE).ok()?;
    match env.call_static_method(
        cls,
        "isAssignable",
        SIG_IS_ASSIGNABLE,
        &[JValue::Object(&f), JValue::Object(&t)],
    ) {
        Ok(JValueOwned::Bool(b)) => {
            let _ = take_exception_quiet(env, "isAssignable");
            Some(b != 0)
        }
        Ok(_) => {
            let _ = take_exception_quiet(env, "isAssignable");
            None
        }
        Err(_) => {
            let _ = take_exception_quiet(env, "isAssignable");
            None
        }
    }
}

/// 求 `from` 作为 `target` 超类型时的完整泛型形式（编码字符串）。
pub fn supertype_of(env: &mut JNIEnv, from: &str, target: &str) -> Option<String> {
    let f = new_string(env, from).ok()?;
    let t = new_string(env, target).ok()?;
    let ret = call_bridge(
        env,
        "supertypeOf",
        SIG_SUPERTYPE,
        &[JValue::Object(&f), JValue::Object(&t)],
        "find generic supertype",
    )
    .ok()?;
    if ret.is_null() {
        return None;
    }
    let js: JString = ret.into();
    get_string(env, &js).ok()
}
