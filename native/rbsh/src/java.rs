//! Java 互操作。
//!
//! 复杂的反射逻辑（重载匹配、类解析、装箱拆箱）放在 Kotlin 侧的
//! `me.lengyu.rbsh.engine.JavaBridge` 中，Rust 只做固定的静态调用，
//! 避免在这里解析 Java 方法签名。

use jni::objects::{GlobalRef, JObject, JObjectArray, JString, JValue, JValueOwned};
use jni::JNIEnv;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use crate::interp::{infer_elem, ArrayVal, Value};

thread_local! {
    /// 当前线程正在执行的会话句柄，用于给 Java 侧创建 lambda 标记对象。
    static CURRENT_SESSION: Cell<i64> = const { Cell::new(0) };

    /// 最近一次错误的 Java 异常对象，供 catch 绑定真实 Throwable。
    static LAST_THROWABLE: RefCell<Option<GlobalRef>> = const { RefCell::new(None) };

    /// 方法引用（`String::toUpperCase` 等）的注册表。
    /// 传给 Java 侧时用负 id 表示「第几条方法引用」，避免与脚本 lambda 指针冲突。
    static METHOD_REFS: RefCell<Vec<(Value, String)>> = const { RefCell::new(Vec::new()) };

    /// 脚本实例对象存入 Java 容器时的注册表，键为实例指针。
    static SCRIPT_OBJECTS: RefCell<HashMap<i64, Value>> = RefCell::new(HashMap::new());
}

/// 注册一个方法引用，返回其负 id（`-1` 表示第 0 条）。
pub fn register_method_ref(target: Value, name: String) -> i64 {
    METHOD_REFS.with(|m| {
        let mut refs = m.borrow_mut();
        refs.push((target, name));
        -(refs.len() as i64)
    })
}

/// 按负 id 取回方法引用。
pub fn method_ref_by_id(id: i64) -> Option<(Value, String)> {
    if id >= 0 {
        return None;
    }
    METHOD_REFS.with(|m| {
        let refs = m.borrow();
        refs.get((-id - 1) as usize)
            .map(|(t, n)| (t.clone(), n.clone()))
    })
}

/// 清空方法引用注册表（每次执行脚本前调用）。
pub fn clear_method_refs() {
    METHOD_REFS.with(|m| m.borrow_mut().clear());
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
    SCRIPT_OBJECTS.with(|m| {
        m.borrow_mut()
            .entry(id)
            .or_insert_with(|| Value::ScriptObj(rc.clone()));
    });
    id
}

/// 按 id 取回脚本实例。
pub fn script_obj_by_id(id: i64) -> Option<Value> {
    SCRIPT_OBJECTS.with(|m| m.borrow().get(&id).cloned())
}

/// 清空脚本实例注册表（每次执行脚本前调用）。
pub fn clear_script_objects() {
    SCRIPT_OBJECTS.with(|m| m.borrow_mut().clear());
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

/// 把 GlobalRef 转成当前栈帧可用的 JObject。
fn global_obj<'local>(g: &GlobalRef) -> JObject<'local> {
    unsafe { JObject::from_raw(g.as_obj().as_raw()) }
}

fn new_string<'local>(env: &mut JNIEnv<'local>, s: &str) -> Result<JString<'local>, String> {
    env.new_string(s).map_err(|e| e.to_string())
}

fn get_string(env: &mut JNIEnv, s: &JString) -> Result<String, String> {
    env.get_string(s)
        .map(|js| js.to_string_lossy().into_owned())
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

/// 把解释器的值装箱成一个 Java 对象（用于 Object[] 实参）。
pub fn to_java<'local>(env: &mut JNIEnv<'local>, v: &Value) -> Result<JObject<'local>, String> {
    match v {
        Value::Null => Ok(JObject::null()),
        Value::Bool(b) => {
            let cls = env.find_class("java/lang/Boolean").map_err(|e| e.to_string())?;
            env.new_object(cls, "(Z)V", &[JValue::Bool(*b as u8)])
                .map_err(|e| e.to_string())
        }
        Value::Int(i) => {
            if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 {
                let cls = env.find_class("java/lang/Integer").map_err(|e| e.to_string())?;
                env.new_object(cls, "(I)V", &[JValue::Int(*i as i32)])
                    .map_err(|e| e.to_string())
            } else {
                let cls = env.find_class("java/lang/Long").map_err(|e| e.to_string())?;
                env.new_object(cls, "(J)V", &[JValue::Long(*i)])
                    .map_err(|e| e.to_string())
            }
        }
        Value::Long(i) => {
            let cls = env.find_class("java/lang/Long").map_err(|e| e.to_string())?;
            env.new_object(cls, "(J)V", &[JValue::Long(*i)])
                .map_err(|e| e.to_string())
        }
        Value::Float(f) => {
            let cls = env.find_class("java/lang/Double").map_err(|e| e.to_string())?;
            env.new_object(cls, "(D)V", &[JValue::Double(*f)])
                .map_err(|e| e.to_string())
        }
        Value::Float32(f) => {
            let cls = env.find_class("java/lang/Float").map_err(|e| e.to_string())?;
            env.new_object(cls, "(F)V", &[JValue::Float(*f)])
                .map_err(|e| e.to_string())
        }
        Value::Str(s) => {
            let js = new_string(env, s)?;
            Ok(js.into())
        }
        Value::Char(c) => {
            let cls = env.find_class("java/lang/Character").map_err(|e| e.to_string())?;
            env.new_object(cls, "(C)V", &[JValue::Char(*c as u16)])
                .map_err(|e| e.to_string())
        }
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
            Ok(match class_object(env, name) {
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
            let items = items.borrow();
            let arr = env
                .new_object_array(items.len() as i32, "java/lang/Object", JObject::null())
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
    let cls = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    match env.call_static_method(cls, method, sig, args) {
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
    let cls = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    match env.call_static_method(cls, method, sig, args) {
        Ok(JValueOwned::Int(i)) => Ok(i),
        Ok(_) => Err(format!("{method} 返回值不是 int")),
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
        // Byte / Short 也按整数处理（intValue 对两者都可用）
        Ok(11) | Ok(12) => Kind::Int,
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
        "创建 lambda 代理",
    )
}

/// 创建 Java 侧的脚本实例标记对象（ScriptHandle）。
fn script_handle<'local>(env: &mut JNIEnv<'local>, id: i64) -> Result<JObject<'local>, String> {
    call_bridge(
        env,
        "scriptHandle",
        "(JJ)Ljava/lang/Object;",
        &[JValue::Long(current_session()), JValue::Long(id)],
        "创建脚本对象句柄",
    )
}

/// 把 Java 返回值归一化为解释器的值。
pub fn from_java(env: &mut JNIEnv, obj: JObject) -> Result<Value, String> {
    scoped(env, 16, |env| from_java_inner(env, obj))
}

fn from_java_inner(env: &mut JNIEnv, obj: JObject) -> Result<Value, String> {
    if obj.is_null() {
        return Ok(Value::Null);
    }
    match object_kind(env, &obj) {
        Kind::Null => Ok(Value::Null),
        // Java 数组（含基本类型数组）先由 bridge 装箱成 Object[]，再逐元素递归转换
        Kind::Array => {
            let arr = call_bridge(
                env,
                "boxArray",
                SIG_BOX_ARRAY,
                &[JValue::Object(&obj)],
                "数组转换",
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
            if let Some(elem) = infer_elem(&arr_val.borrow()) {
                arr_val.set_elem(&elem);
            }
            Ok(Value::Array(arr_val))
        }
        Kind::Str => {
            let js: JString = obj.into();
            Ok(Value::Str(get_string(env, &js)?))
        }
        Kind::Int => match call_prim(env, &obj, "intValue", "()I") {
            Some(JValueOwned::Int(i)) => Ok(Value::Int(i as i64)),
            _ => as_object(env, &obj),
        },
        Kind::Long => match call_prim(env, &obj, "longValue", "()J") {
            Some(JValueOwned::Long(l)) => Ok(Value::Long(l)),
            _ => as_object(env, &obj),
        },
        Kind::Double => match call_prim(env, &obj, "doubleValue", "()D") {
            Some(JValueOwned::Double(d)) => Ok(Value::Float(d)),
            _ => as_object(env, &obj),
        },
        Kind::Float => match call_prim(env, &obj, "floatValue", "()F") {
            Some(JValueOwned::Float(f)) => Ok(Value::Float32(f)),
            _ => as_object(env, &obj),
        },
        Kind::Bool => match call_prim(env, &obj, "booleanValue", "()Z") {
            Some(JValueOwned::Bool(b)) => Ok(Value::Bool(b != 0)),
            _ => as_object(env, &obj),
        },
        Kind::Char => match call_prim(env, &obj, "charValue", "()C") {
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
        .map_err(|e| format!("保存 Java 引用失败: {e}"))?;
    Ok(Value::Obj(g))
}

fn call_prim<'local>(
    env: &mut JNIEnv<'local>,
    obj: &JObject,
    name: &str,
    sig: &str,
) -> Option<JValueOwned<'local>> {
    env.call_method(obj, name, sig, &[]).ok()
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
    from_java(env, ret)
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
        let read = (|| -> Result<Vec<Value>, String> {
            let boxed = call_bridge(
                env,
                "boxArray",
                SIG_BOX_ARRAY,
                &[JValue::Object(&el)],
                "数组回写",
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
            let n = items.len().min(vals.len());
            for j in 0..n {
                items[j] = vals[j].clone();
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
        &format!("调用 {method}"),
    )?;
    sync_args_back(env, &arr, args);
    // builder 链（`sb.append(x).append(y)`）每次都返回 this：直接复用原来的
    // GlobalRef，省掉一次 NewGlobalRef + DeleteGlobalRef 和全局引用表的增删。
    if matches!(target, Value::Obj(_)) && env.is_same_object(&obj, &ret).unwrap_or(false) {
        return Ok(target.clone());
    }
    from_java(env, ret)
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
        return Some(Err(format!("Array.{method} 缺少值参数")));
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

pub fn call_static(
    env: &mut JNIEnv,
    class: &str,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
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
        &format!("调用静态方法 {class}.{method}"),
    )?;
    sync_args_back(env, &arr, args);
    from_java(env, ret)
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
        &format!("读取静态字段 {class}.{name}"),
    )?;
    from_java(env, ret)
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
        &format!("读取字段 {name}"),
    )?;
    from_java(env, ret)
}

pub fn iterate(env: &mut JNIEnv, v: &Value) -> Result<Vec<Value>, String> {
    scoped(env, 16, |env| iterate_inner(env, v))
}

fn iterate_inner(env: &mut JNIEnv, v: &Value) -> Result<Vec<Value>, String> {
    let obj = to_java(env, v)?;
    if obj.is_null() {
        return Err("java.lang.NullPointerException: 不能遍历 null".to_string());
    }
    let ret = call_bridge(
        env,
        "iterate",
        SIG_ITERATE,
        &[JValue::Object(&obj)],
        "遍历",
    )?;
    if ret.is_null() {
        return Err(format!("{} 不可遍历", to_string_value(env, v)));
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
        &format!("写入字段 {name}"),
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
        &format!("写入静态字段 {class}.{name}"),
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
    let cls = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(cls, "isClass", SIG_IS_CLASS, &[JValue::Object(&s)]);
    let _ = take_exception_quiet(env, "isClass");
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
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
    let bridge = env.find_class(BRIDGE).map_err(|e| e.to_string())?;
    let r = env.call_static_method(
        bridge,
        "hasStaticMethod",
        SIG_HAS_STATIC,
        &[
            JValue::Object(&cls),
            JValue::Object(&name),
            JValue::Object(&arr),
        ],
    );
    let _ = take_exception_quiet(env, "hasStaticMethod");
    Ok(matches!(r, Ok(JValueOwned::Bool(b)) if b != 0))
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
        "获取类元数据",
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
        "获取方法元数据",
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
        &format!("获取 {class} 的 Class 对象"),
    )?;
    from_java(env, ret)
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
        &format!("创建 {class} 的代理"),
    )?;
    from_java(env, ret)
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
    let _ = take_exception_quiet(env, "宿主回调");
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
        "读取类型参数",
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
        "读取方法泛型签名",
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
        "读取构造器泛型签名",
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
        "读取字段泛型类型",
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
        "查找泛型父类型",
    )
    .ok()?;
    if ret.is_null() {
        return None;
    }
    let js: JString = ret.into();
    get_string(env, &js).ok()
}
