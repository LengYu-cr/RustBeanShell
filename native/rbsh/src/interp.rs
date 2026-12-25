//! 树遍历解释器。

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use crate::java::ObjRef;
use jni::objects::{GlobalRef, JObject};
use jni::JNIEnv;

use crate::ast::*;
use crate::java;
use crate::parser;

/// FNV-1a 哈希器：脚本变量名通常很短，SipHash 的固定开销远大于实际哈希成本。
/// 这里只用于作用域表这类内部结构，不涉及安全场景。
pub struct FastHasher(u64);

/// 直接算 FNV-1a（与 [`FastHasher`] 同算法）：槽位扫描先比哈希再比名字，
/// 热循环里每轮多次查找的线性扫描从字符串比较降为整数比较。
#[inline]
fn str_hash(name: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in name.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

impl Default for FastHasher {
    #[inline]
    fn default() -> Self {
        FastHasher(0xcbf2_9ce4_8422_2325)
    }
}

impl std::hash::Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        self.0 = h;
    }
}

/// 放进线性槽位的绑定上限。函数帧、循环体通常只有几个变量：线性比较名字比哈希快，
/// 也不用为哈希表分配内存；超过上限的绑定进入哈希表溢出区。
const SLOT_CAP: usize = 6;

type ScopeMapTy = std::hash::BuildHasherDefault<FastHasher>;

#[derive(Clone)]
struct Slot {
    name: Rc<str>,
    /// 名字的 FNV-1a（[`str_hash`]）：扫描时先比哈希，命中再比名字。
    hash: u64,
    v: Value,
    /// 显式声明过的类型（`var` 与隐式声明为 None）。
    ty: Option<Rc<TypeRef>>,
}

/// 一个局部作用域：变量名 → 值，外加显式声明过的变量类型。
/// 类型表用于赋值时按声明类型收口，避免 `float f = 0; f = 1;` 之后退化成 int。
/// 前几个绑定放在线性槽位里（见 [`SLOT_CAP`]），其余进入哈希表溢出区。
/// 使用 FNV 哈希，且 BuildHasherDefault 为零大小类型，建表时不需要初始化随机种子。
#[derive(Clone, Default)]
pub struct Scope {
    slots: Vec<Slot>,
    vars: HashMap<Rc<str>, Value, ScopeMapTy>,
    tys: HashMap<Rc<str>, Rc<TypeRef>, ScopeMapTy>,
}

/// `var` 是推断类型，没有收口语义，不登记类型。
fn decl_ty(ty: &TypeRef) -> Option<Rc<TypeRef>> {
    if raw_simple(&ty.raw) != "var" {
        Some(Rc::new(ty.clone()))
    } else {
        None
    }
}

impl Scope {
    fn slot(&self, name: &str) -> Option<usize> {
        let h = str_hash(name);
        self.slots
            .iter()
            .position(|s| s.hash == h && &*s.name == name)
    }

    fn get(&self, name: &str) -> Option<&Value> {
        match self.slot(name) {
            Some(i) => Some(&self.slots[i].v),
            None => self.vars.get(name),
        }
    }

    /// 记录无类型的绑定（隐式声明、catch 变量、模式绑定等）。
    fn insert(&mut self, name: impl Into<Rc<str>>, v: Value) {
        self.put(name.into(), None, v);
    }

    /// 按声明类型收口后写入，并记住类型，供后续赋值复用。
    fn insert_typed(&mut self, name: Rc<str>, ty: &TypeRef, v: Value) {
        let v = coerce_decl(ty, v);
        self.put(name, decl_ty(ty), v);
    }

    /// 同 [`Self::insert_typed`]，但类型已经是共享的 `Rc`（函数形参），不克隆类型。
    fn insert_typed_rc(&mut self, name: Rc<str>, ty: Rc<TypeRef>, v: Value) {
        let v = coerce_decl(&ty, v);
        let keep = raw_simple(&ty.raw) != "var";
        self.put(name, if keep { Some(ty) } else { None }, v);
    }

    /// 写入**已经完成收口**的值（收口可能要在 env 上做，见 `coerce_decl_java`）。
    fn insert_decl(&mut self, name: impl Into<Rc<str>>, ty: &TypeRef, v: Value) {
        self.put(name.into(), decl_ty(ty), v);
    }

    fn put(&mut self, name: Rc<str>, ty: Option<Rc<TypeRef>>, v: Value) {
        if let Some(i) = self.slot(&name) {
            let s = &mut self.slots[i];
            s.v = v;
            s.ty = ty;
            return;
        }
        if let Some(slot) = self.vars.get_mut(&name) {
            *slot = v;
            if let Some(ty) = ty {
                self.tys.insert(name, ty);
            }
            return;
        }
        if self.slots.len() < SLOT_CAP {
            let hash = str_hash(&name);
            self.slots.push(Slot { name, hash, v, ty });
        } else {
            if let Some(ty) = ty {
                self.tys.insert(name.clone(), ty);
            }
            self.vars.insert(name, v);
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.slot(name).is_some() || self.vars.contains_key(name)
    }

    fn declared_type(&self, name: &str) -> Option<&TypeRef> {
        match self.slot(name) {
            Some(i) => self.slots[i].ty.as_deref(),
            None => self.tys.get(name).map(|t| &**t),
        }
    }

    /// 直接覆盖槽位（收口由调用方完成）。
    fn set(&mut self, name: &str, v: Value) {
        if let Some(i) = self.slot(name) {
            self.slots[i].v = v;
        } else if let Some(slot) = self.vars.get_mut(name) {
            *slot = v;
        }
    }

    /// 按声明类型收口后原地赋值；变量不在本作用域时返回 None。
    /// 返回写入后的值，避免调用方再查一次表。
    fn assign(&mut self, name: &str, v: Value) -> Option<Value> {
        let ty = match self.slot(name) {
            Some(i) => {
                let s = &mut self.slots[i];
                let v = match &s.ty {
                    Some(ty) => coerce_decl(ty, v),
                    None => v,
                };
                s.v = v.clone();
                return Some(v);
            }
            None => self.tys.get(name),
        };
        let slot = self.vars.get_mut(name)?;
        let v = match ty {
            Some(ty) => coerce_decl(ty, v),
            None => v,
        };
        *slot = v.clone();
        Some(v)
    }

    /// 取出所有绑定（模式匹配后并入外层作用域时使用）。
    fn into_vars(self) -> HashMap<Rc<str>, Value, ScopeMapTy> {
        let mut vars = self.vars;
        for s in self.slots {
            vars.insert(s.name, s.v);
        }
        vars
    }

    /// 顺序遍历全部绑定（槽位在前，溢出区按哈希顺序）。
    fn entries(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.slots
            .iter()
            .map(|s| (&*s.name, &s.v))
            .chain(self.vars.iter().map(|(k, v)| (&**k, v)))
    }
}

type ScopeMap = Scope;

/// 栈上的一个作用域帧。闭包直接持有这些 `Rc` 而不是克隆内容：
/// 闭包对被捕获变量的修改才会落到活的作用域上，创建闭包也不再整份复制作用域链。
fn new_scope() -> Rc<RefCell<ScopeMap>> {
    Rc::new(RefCell::new(ScopeMap::default()))
}

/// 顶层作用域固定住在栈底 `scopes[0]`（挂起/恢复、宿主 setGlobal 都依赖这一点）。

/// 脚本自身对象的类名：顶层 `this` 指向它，`this.x` 直接读写顶层变量。
const SCRIPT_THIS: &str = "<script>";

/// `this.interpreter` 的轻量句柄占位符（bsh 兼容：支持 eval / set / get / source）。
const INTERP_HANDLE: &str = "@interp";

/// 脚本 lambda 在 Java 侧的标记类，相当于 bsh 的 `bsh.BshLambda`。
/// `getClass()` 返回它，`toString()` 用 `<lambda: (p1,p2)>`。
const LAMBDA_MARKER_CLASS: &str = "me.lengyu.rbsh.engine.LambdaHandle";

/// 顶层 `this` 的 BeanShell 风格内建方法名（对应 `bsh.This` 的公开 API）。
fn is_script_this_builtin(name: &str) -> bool {
    matches!(
        name,
        "getClassLoader" | "getNameSpace" | "invokeMethod" | "getInterface" | "eval"
    )
}

pub struct ScriptInstance {
    pub class: String,
    pub fields: HashMap<String, Value>,
    /// 宿主生成的 Java 子类实例；只有匿名继承 Java 类的实例才有。
    /// 脚本字段未命中时回落到它做反射读写，转 Java 句柄时也优先用它。
    pub java_handle: Option<GlobalRef>,
}

thread_local! {
    /// 当前线程正在执行 eval 的会话。只在该会话的脚本线程上、持有闸门期间有效，
    /// 供 `to_java` 在把闭包以 id 标记交给 Java 时直接登记进会话的 lambda 表。
    static SESSION_PTR: std::cell::Cell<*mut Session> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// 在当前线程上登记正在执行脚本的会话，离开作用域时恢复成进入前的值。
///
/// 守卫可嵌套：eval 线程在 Java 回调里重入时，内层守卫退出后外层 eval 的登记仍在。
pub struct SessionPtrGuard {
    prev: *mut Session,
}

pub fn set_current_session(s: &mut Session) -> SessionPtrGuard {
    let prev = SESSION_PTR.with(|p| p.replace(s as *mut Session));
    SessionPtrGuard { prev }
}

impl SessionPtrGuard {
    /// 本入口的会话已被释放：进入前的登记若也指向它，就不能再恢复回去。
    pub fn disarm(&mut self) {
        self.prev = std::ptr::null_mut();
    }
}

impl Drop for SessionPtrGuard {
    fn drop(&mut self) {
        let prev = self.prev;
        SESSION_PTR.with(|p| p.set(prev));
    }
}

/// 把即将交给 Java 的闭包登记到当前会话（没有会话时什么也不做）。
///
/// 这条路径只带走 id 标记对象，Java 侧没有可跟踪的代理，登记后固定不回收。
pub fn register_lambda_current(c: Rc<Closure>) {
    let id = c.id as usize;
    SESSION_PTR.with(|p| {
        let ptr = p.get();
        if !ptr.is_null() {
            // SAFETY: 指针只由 set_current_session 在持有 &mut Session 时写入，
            // 守卫存活期间该借用一直有效，且只在同一线程上读取。
            unsafe {
                (*ptr).lambdas.insert(id, c);
                (*ptr).pinned_lambdas.insert(id);
            }
        }
    });
}

/// lambda 标记对象回到脚本时，按 id 找回原闭包（非负 id）或方法引用（负 id）。
pub fn lambda_value_by_id(id: i64) -> Option<Value> {
    if id < 0 {
        return java::method_ref_value_by_id(id);
    }
    SESSION_PTR.with(|p| {
        let ptr = p.get();
        if ptr.is_null() {
            return None;
        }
        // SAFETY: 与 register_lambda_current 相同，指针只在持有 &mut Session 时写入。
        unsafe { (*ptr).lambdas.get(&(id as usize)).cloned() }.map(Value::Lambda)
    })
}

/// 拷贝语句列表，并把行号表里原地址的条目对应到新地址。
/// 语句列表深拷贝后，所有嵌套语句列表的缓冲区地址都变了。新旧两棵树结构相同，
/// 对应着走一遍，把行号表里原地址的条目复制到新地址。表达式里的 lambda 不处理。
fn remap_cloned_lines(
    from: &[Stmt],
    to: &[Stmt],
    table: &HashMap<usize, Vec<usize>>,
    out: &mut Vec<(usize, Vec<usize>)>,
) {
    if let Some(lines) = table.get(&(from.as_ptr() as usize)) {
        out.push((to.as_ptr() as usize, lines.clone()));
    }
    for (a, b) in from.iter().zip(to) {
        remap_stmt_lines(a, b, table, out);
    }
}

fn remap_stmt_lines(
    a: &Stmt,
    b: &Stmt,
    table: &HashMap<usize, Vec<usize>>,
    out: &mut Vec<(usize, Vec<usize>)>,
) {
    match (a, b) {
        (Stmt::Block(x), Stmt::Block(y)) => remap_cloned_lines(x, y, table, out),
        (
            Stmt::If {
                then_branch: xt,
                else_branch: xe,
                ..
            },
            Stmt::If {
                then_branch: yt,
                else_branch: ye,
                ..
            },
        ) => {
            remap_stmt_lines(xt, yt, table, out);
            if let (Some(x), Some(y)) = (xe, ye) {
                remap_stmt_lines(x, y, table, out);
            }
        }
        (Stmt::While { body: x, .. }, Stmt::While { body: y, .. })
        | (Stmt::DoWhile { body: x, .. }, Stmt::DoWhile { body: y, .. })
        | (Stmt::ForEach { body: x, .. }, Stmt::ForEach { body: y, .. })
        | (Stmt::Labeled { body: x, .. }, Stmt::Labeled { body: y, .. })
        | (Stmt::Synchronized { body: x, .. }, Stmt::Synchronized { body: y, .. }) => {
            remap_stmt_lines(x, y, table, out)
        }
        (Stmt::For { init: xi, body: xb, .. }, Stmt::For { init: yi, body: yb, .. }) => {
            if let (Some(x), Some(y)) = (xi, yi) {
                remap_stmt_lines(x, y, table, out);
            }
            remap_stmt_lines(xb, yb, table, out);
        }
        (
            Stmt::Try {
                body: xb,
                catches: xc,
                finally: xf,
                ..
            },
            Stmt::Try {
                body: yb,
                catches: yc,
                finally: yf,
                ..
            },
        ) => {
            remap_stmt_lines(xb, yb, table, out);
            for (x, y) in xc.iter().zip(yc) {
                remap_cloned_lines(&x.body, &y.body, table, out);
            }
            if let (Some(x), Some(y)) = (xf, yf) {
                remap_stmt_lines(x, y, table, out);
            }
        }
        (Stmt::Switch { sections: xs, .. }, Stmt::Switch { sections: ys, .. }) => {
            for (x, y) in xs.iter().zip(ys) {
                let xb = match x {
                    SwitchSection::Case { body, .. } => body,
                    SwitchSection::Default { body, .. } => body,
                };
                let yb = match y {
                    SwitchSection::Case { body, .. } => body,
                    SwitchSection::Default { body, .. } => body,
                };
                remap_cloned_lines(xb, yb, table, out);
            }
        }
        (Stmt::Func(x), Stmt::Func(y)) => remap_cloned_lines(&x.body, &y.body, table, out),
        (Stmt::Class(x), Stmt::Class(y)) => {
            remap_cloned_lines(&x.static_init, &y.static_init, table, out);
            for (xi, yi) in x.instance_init.iter().zip(&y.instance_init) {
                remap_cloned_lines(&xi.body, &yi.body, table, out);
            }
            for (xm, ym) in x.methods.iter().zip(&y.methods) {
                remap_cloned_lines(&xm.body, &ym.body, table, out);
            }
            for (xc, yc) in x.ctors.iter().zip(&y.ctors) {
                remap_cloned_lines(&xc.body, &yc.body, table, out);
            }
        }
        _ => {}
    }
}

pub struct Closure {
    /// 注册 id。单调递增而不是闭包地址：lambda 表每次 eval 开头清空，
    /// 地址会被新闭包复用，旧代理就会静默调到别的闭包。
    pub id: i64,
    pub params: Vec<Param>,
    /// 与 AST 共享同一份函数体；地址不变，行号表直接按原地址命中。
    pub body: Rc<LambdaBody>,
    /// 捕获的作用域帧（含栈底的顶层作用域），与执行栈共享同一份 `Rc`：
    /// 闭包体对被捕获变量的读写直接作用在创建它的那层作用域上（与 bsh 的命名空间
    /// 共享语义一致），调用结束后不需要写回。
    pub captured: Vec<Rc<RefCell<ScopeMap>>>,
    pub this_obj: Option<Value>,
    pub this_class: Option<String>,
}

/// 脚本数组：元素列表 + 创建时的组件类型，用于数组协变检查（ArrayStoreException）。
///
/// `Deref` 到内部的 `RefCell<Vec<Value>>`，读取/写入元素的既有代码仍可直接 `.borrow()`。
pub struct ArrayVal {
    items: RefCell<Vec<Value>>,
    /// 组件类型（`String`、`String[]` 等）；基本类型数组与来源不明的数组为 None。
    elem: RefCell<Option<String>>,
}

impl ArrayVal {
    pub fn new(items: Vec<Value>) -> Rc<ArrayVal> {
        Rc::new(ArrayVal {
            items: RefCell::new(items),
            elem: RefCell::new(None),
        })
    }

    /// 带组件类型的数组（`new T[n]`、`new T[]{...}`）。
    pub fn typed(items: Vec<Value>, elem: &str) -> Rc<ArrayVal> {
        Rc::new(ArrayVal {
            items: RefCell::new(items),
            elem: RefCell::new(Some(elem.to_string())),
        })
    }

    pub fn elem_type(&self) -> Option<String> {
        self.elem.borrow().clone()
    }

    pub fn set_elem(&self, elem: &str) {
        *self.elem.borrow_mut() = Some(elem.to_string());
    }
}

impl std::ops::Deref for ArrayVal {
    type Target = RefCell<Vec<Value>>;

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

pub struct ClassInfo {
    pub def: ClassDef,
    pub statics: HashMap<String, Value>,
    pub inited: bool,
}

#[derive(Clone)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    /// Java `byte` / `short`：只在值「来自 Java」（方法返回、数组元素）时出现，
    /// 目的是回传给 Java 时仍按原类型装箱、匹配 `f(byte)` / `f(short)` 重载。
    /// 一旦参与脚本运算就提升为 `Int`（与 Java 的窄类型提升一致）。
    Byte(i64),
    Short(i64),
    /// Java `long`：与 `int` 分开保存，用于重载分派与装箱（`java.lang.Long`）。
    Long(i64),
    Float(f64),
    /// Java `float`：与 `double` 分开保存，用于重载分派与装箱（`java.lang.Float`）。
    Float32(f32),
    Str(Rc<str>),
    /// Java `char`：16 位无符号，允许孤立代理项（`'\uD800'`）。
    /// Rust 的 `char` 表示不了代理项，所以这里存 u16 而不是 char。
    Char(u16),
    Obj(ObjRef),
    Array(Rc<ArrayVal>),
    ScriptObj(Rc<RefCell<ScriptInstance>>),
    ClassRef(String),
    Lambda(Rc<Closure>),
    MethodRef(Box<Value>, String),
}

impl Value {
    fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Int(i) | Value::Byte(i) | Value::Short(i) => *i != 0,
            Value::Long(i) => *i != 0,
            Value::Float(f) => *f != 0.0,
            Value::Float32(f) => *f != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::Char(c) => *c != 0,
            Value::Obj(_)
            | Value::Array(_)
            | Value::ScriptObj(_)
            | Value::ClassRef(_)
            | Value::Lambda(_)
            | Value::MethodRef(_, _) => true,
        }
    }
}

enum Flow {
    Normal,
    Break(Option<String>),
    Continue(Option<String>),
    Return(Value),
    /// switch 表达式中的 `yield`
    Yield(Value),
}

type Rt = Result<Flow, String>;

const MAX_DEPTH: usize = 500;

/// 脚本内嵌套 `eval` / `source` 的层数上限，见 `run_file`。
const MAX_SOURCE_DEPTH: usize = 64;

/// 输出缓冲阈值：攒满这么多字符才跨一次 JNI 送给宿主。
const OUT_FLUSH_BYTES: usize = 8192;

/// 输出最长滞留时间：到点就冲刷，保证长跑脚本的日志不憋着。
const OUT_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

enum LoopAction {
    Next,
    Break,
    Return(Value),
    Propagate(Flow),
}

/// 进行中循环的变量登记，见 [`Session::loop_snaps`]。
enum LoopSnap {
    /// classic for：循环变量在 `src` 帧里（init 声明的那份，整个循环共用一个变量）。
    Named { name: Rc<str>, src: Rc<RefCell<ScopeMap>> },
    /// for-each：元素变量的专用帧，每轮覆盖值；捕获时整帧复制。
    Frame(Rc<RefCell<ScopeMap>>),
}

pub struct Session {
    host: GlobalRef,
    /// 会话在 Java 侧的唯一键（句柄表、lambda / 脚本回调标记都用它）。
    ///
    /// 不能用 `Box::into_raw` 的裸地址：会话释放后分配器可能把同一地址分给新会话，
    /// 旧会话留在别的线程上的句柄块缓存、待归还的槽位、逃逸的回调标记会全部串到新会话上。
    key: i64,
    /// 自检钩子开关：宿主是 debug 包里的 `ScriptProbe` 时打开（release 包没有这个类）。
    /// 打开后脚本可以调用 `__rbsh_panic()` 主动触发一次 Rust panic。
    pub(crate) probe_hooks: bool,
    scopes: Vec<Rc<RefCell<ScopeMap>>>,
    /// 进行中的循环变量快照登记（classic for 的声明变量 / for-each 的元素变量）。
    /// lambda / 匿名类创建时把这些变量的当前值收进一个私有帧加到捕获链最内层，
    /// 等价于旧实现的「每轮复制一份循环变量」：闭包拿到的是当轮的值。
    /// classic for 的循环变量本体只有一个（Java 语义，体内赋值跨轮持久），
    /// for-each 的元素变量是专用帧每轮覆盖值。栈式登记：进入循环 push，
    /// 所有出口（正常、break/return、异常、会话关闭）truncate 回基线。
    loop_snaps: Vec<LoopSnap>,
    /// 顶层函数支持重载：同名函数按形参签名区分。
    funcs: HashMap<String, Rc<Vec<Rc<FuncDef>>>>,
    /// 宿主注入的顶层函数：名字 → (接收者实例, Java 方法名)。
    ///
    /// 只在脚本没有同名顶层函数时生效（脚本定义优先），
    /// 调用时交给 `java::invoke` 完成重载分派。
    host_funcs: HashMap<String, (Value, String)>,
    imports: HashMap<String, String>,
    wildcards: Vec<String>,
    static_imports: Vec<(String, Option<String>)>,
    /// 类名解析结果缓存：`String` → `java.lang.String`。
    ///
    /// 解析一次要走 Kotlin 反射（`is_class`）逐包探测，循环里每次静态调用都做
    /// 一遍就是纯 JNI 开销。导入语句会改变解析结果，因此在 `do_import` 里整体清空。
    resolved_names: HashMap<String, String>,
    /// 静态快路径的可见性缓存：简单名 → 是否被通配符导入遮蔽。
    ///
    /// 判定要走 `is_class` 逐包探测，热循环里不能每轮做一次；导入变化时整体清空。
    shadowed_names: HashMap<String, bool>,
    /// `java::is_class` 的结果缓存（含否定结果）。
    ///
    /// 找不到的类名要跨桥逐包探测，最慢；同一会话里反复引用同一个不存在的名字
    /// 不能每次都探一遍。宿主随时可能加载新的 dex，所以每次 eval 开始和
    /// import 变化时整体清空，不在整个会话期内长期缓存。
    class_exists: HashMap<String, bool>,
    /// `{ ... }` 语句列表地址 → 各语句起始行，由解析器给出，每次 eval 替换。
    block_lines: HashMap<usize, Vec<usize>>,
    classes: HashMap<String, ClassInfo>,
    this_stack: Vec<Value>,
    /// 每个实例方法/构造器帧的局部作用域下界（该帧第一个作用域的下标）。
    /// 用来保证「方法局部变量 → 当前实例字段 → 外层脚本变量」的解析顺序。
    scope_floors: Vec<usize>,
    class_stack: Vec<String>,
    last_value: Value,
    depth: usize,
    /// 脚本 lambda 注册表：Java 侧回调时按 id 查找闭包。
    lambdas: HashMap<usize, Rc<Closure>>,
    /// 不能按代理回收的 id：经 `LambdaHandle` 标记对象交给 Java（没有代理可跟踪），
    /// 或绑定在脚本对象 / 匿名接口实例上（实例存活期间随时可能再为同一 id 建代理）。
    /// 只有 `proxy_for` 为脚本 lambda 建的代理才按 Kotlin 侧的 `WeakReference` 回收。
    pinned_lambdas: HashSet<usize>,
    /// 匿名接口类实例的弱引用，按类名分组。每次 `new Iface() {...}` 都会往 `classes`
    /// 登记一个新的 `$anonN` 类定义；实例全部销毁后由 `prune_anon_classes` 把定义
    /// 一并删掉，避免 REPL 反复执行时这些条目只增不减。
    anon_live: HashMap<String, Vec<Weak<RefCell<ScriptInstance>>>>,
    /// 继承 Java 类的脚本类（含匿名类）：脚本侧类名 → Java 父类全名，供 `super.m()` 使用。
    java_super_names: HashMap<String, String>,
    /// 下一个 lambda 注册 id，跨 eval 只增不减，保证旧代理不会命中新闭包。
    next_lambda_id: i64,
    /// 脚本自身对象：顶层 `this` 指向它，多次 eval 之间保持同一实例。
    script_this: Rc<RefCell<ScriptInstance>>,
    /// 当前脚本声明的包名（`package a.b.c;`）。没有声明时为 None。
    package: Option<String>,
    /// 脚本根目录（宿主传入），包路径相对于它展开。
    script_root: Option<PathBuf>,
    /// 当前正在执行的脚本文件路径。
    source_path: Option<PathBuf>,
    /// 本次执行中已经加载过的文件（绝对路径），避免重复解析。
    loaded: HashSet<String>,
    /// 正在加载的文件，用于打断循环依赖。
    loading: HashSet<String>,
    /// 尚未送到宿主的标准输出缓冲：攒够一批再跨一次 JNI。
    pending_out: String,
    /// 上次冲刷输出的时刻：长时间运行的脚本也能及时看到日志。
    last_flush: std::time::Instant,
    /// 会话已被宿主销毁。仍在执行的脚本在下一次调用 / 语句列表处停止。
    destroyed: std::sync::atomic::AtomicBool,
    /// 正在执行的脚本层数（脚本内 `this.eval(...)` 会重入 `run_file`）。
    run_depth: usize,
    /// 脚本顶层作用域的数量。函数帧回查外层变量时最多到这里，
    /// 更内层的作用域属于调用方的函数帧，不可见。
    global_floor: usize,
    /// 进行中的 JNI 入口数。销毁时不为 0，会话内存推迟到最后一个入口退出再释放，
    /// 否则挂起中被唤醒的线程会解引用已释放的 `Session`。
    active_entries: std::sync::atomic::AtomicUsize,
}

/// 线程挂起期间被摘出会话的解释器状态（见 [`Session::suspend_frames`]）。
pub struct ThreadFrames {
    /// 所属会话句柄。会话销毁时据此丢弃本线程还挂着的帧，
    /// 否则帧里的 `Rc`（脚本对象、数组、闭包）会一直活到线程退出。
    /// 只要有线程挂起在该会话上，会话内存就不会被释放，句柄不会在此期间被复用。
    pub session: i64,
    /// 挂起所在的线程。同一会话可以有多个线程同时挂起（如一个在 `sleep`、
    /// 一个在等监视器），恢复时必须按线程取回自己的帧，否则先醒的线程会接走别人的帧。
    pub thread: std::thread::ThreadId,
    /// 顶层作用域之上的调用帧。
    scopes: Vec<Rc<RefCell<ScopeMap>>>,
    scope_floors: Vec<usize>,
    this_stack: Vec<Value>,
    class_stack: Vec<String>,
    last_value: Value,
    depth: usize,
    // 「本次文件」的运行状态：挂起期间同一会话里别的线程会跑别的脚本，
    // 留在会话里会被覆盖，恢复后 A 的脚本就按 B 的 package / 路径继续执行。
    package: Option<String>,
    source_path: Option<PathBuf>,
    script_root: Option<PathBuf>,
    loaded: HashSet<String>,
    loading: HashSet<String>,
    pending_out: String,
}

// ---------------------------------------------------------------- 基础工具

/// double 的显示遵循 Java `Double.toString`：[1e-3, 1e7) 用小数形式，
/// 其余用科学计数法（`1.0E20`、`1.0E-4`），小数点后至少保留一位。
pub(crate) fn fmt_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let a = f.abs();
    if a == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    if (1e-3..1e7).contains(&a) {
        let s = format!("{f}");
        if s.contains('.') {
            s
        } else {
            format!("{s}.0")
        }
    } else {
        // Rust 输出 `1e20`，改成 Java 的 `1.0E20`（尾数至少两位有效数字）。
        let mut s = format!("{f:e}");
        if !s.contains('.') {
            s = format!("{f:.1e}");
        }
        let (mant, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
        format!("{mant}E{exp}")
    }
}

/// float 的显示遵循 Java `Float.toString`：按 f32 的最短表示输出，
/// 不能先转成 f64 再打印（否则 `0.1f` 会变成 0.10000000149011612）。
pub(crate) fn fmt_float32(f: f32) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        };
    }
    let a = f.abs();
    if a == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }
    // Java 在 [1e-3, 1e7) 区间用小数形式，其余用科学计数法。
    if (1e-3..1e7).contains(&a) {
        let s = format!("{f}");
        if s.contains('.') {
            s
        } else {
            format!("{s}.0")
        }
    } else {
        // Rust 输出 `1.234e8`，改成 Java 的 `1.234E8`。
        // Java 的科学计数法尾数至少两位有效数字（`Float.MIN_VALUE` 是 `1.4E-45`
        // 而不是 `1.0E-45`），最短表示只有一位时补一位。
        let mut s = format!("{f:e}");
        let (mant, _) = s.split_once('e').unwrap_or((s.as_str(), "0"));
        if !mant.contains('.') {
            s = format!("{f:.1e}");
        }
        let (mant, exp) = s.split_once('e').unwrap_or((s.as_str(), "0"));
        format!("{mant}E{exp}")
    }
}

fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i),
        Value::Float(f) => Some(*f as i64),
        Value::Float32(f) => Some(*f as i64),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Char(c) => Some(*c as i64),
        _ => None,
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        Value::Float32(f) => Some(*f as f64),
        Value::Char(c) => Some(*c as i64 as f64),
        _ => None,
    }
}

/// 取 f32 视角的值：float 原样返回，整型/char 按 Java 拓宽规则转换。
fn as_f32(v: &Value) -> Option<f32> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i as f32),
        Value::Float32(f) => Some(*f),
        Value::Float(f) => Some(*f as f32),
        Value::Char(c) => Some(*c as i64 as f32),
        _ => None,
    }
}

/// `String.equalsIgnoreCase` 的字符归一化：先小写再大写（与 JDK 一致）。
/// 映射结果不止一个字符时保持原字符，对应 JDK 对 `char` 重载的「单字符映射」规则。
fn java_case_key(c: char) -> char {
    fn one(mut it: impl Iterator<Item = char>, orig: char) -> char {
        match (it.next(), it.next()) {
            (Some(x), None) => x,
            _ => orig,
        }
    }
    one(one(c.to_lowercase(), c).to_uppercase(), c)
}

fn int_operand(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i),
        Value::Char(c) => Some(*c as i64),
        _ => None,
    }
}

fn is_long(v: &Value) -> bool {
    matches!(v, Value::Long(_))
}

/// `Field.getInt()` 一类基础类型 getter 的数值读取。
fn field_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i),
        Value::Char(c) => Some(*c as i64),
        Value::Bool(b) => Some(*b as i64),
        Value::Float32(f) => Some(*f as i64),
        Value::Float(f) => Some(*f as i64),
        _ => None,
    }
}

/// `Field.getDouble()` 一类浮点 getter 的数值读取。
fn field_to_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Some(*i as f64),
        Value::Char(c) => Some(*c as f64),
        Value::Float32(f) => Some(*f as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

fn type_name(v: &Value) -> &'static str {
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

/// 运行时类名，用于异常消息（如 ArrayStoreException）与反射展示。
/// bsh 的错误文案：`Method name(t1, t2) not found in class'X'`（`StringUtil.methodString`）。
fn method_not_found(env: &mut JNIEnv, class: &str, name: &str, vals: &[Value]) -> String {
    let types: Vec<String> = vals.iter().map(|v| value_class_name(env, v)).collect();
    format!("Method {name}({}) not found in class'{class}'", types.join(", "))
}

fn value_class_name(env: &mut JNIEnv, v: &Value) -> String {
    match v {
        Value::Bool(_) => "java.lang.Boolean".to_string(),
        Value::Int(_) => "java.lang.Integer".to_string(),
            Value::Byte(_) => "java.lang.Byte".to_string(),
            Value::Short(_) => "java.lang.Short".to_string(),
        Value::Long(_) => "java.lang.Long".to_string(),
        Value::Float(_) => "java.lang.Double".to_string(),
        Value::Float32(_) => "java.lang.Float".to_string(),
        Value::Char(_) => "java.lang.Character".to_string(),
        Value::Str(_) => "java.lang.String".to_string(),
        Value::Array(a) => array_class_name(a),
        Value::ScriptObj(rc) => rc.borrow().class.clone(),
        Value::ClassRef(c) => c.clone(),
        Value::Obj(_) => {
            if let Ok(c) = java::invoke(env, v, "getClass", &[]) {
                if let Ok(Value::Str(s)) = java::invoke(env, &c, "getName", &[]) {
                    return s.to_string();
                }
            }
            "java.lang.Object".to_string()
        }
        _ => "java.lang.Object".to_string(),
    }
}

/// 归一化类型名：去掉 `java.lang.` 前缀，便于与源码里的简单名比较。
fn norm_type(t: &str) -> &str {
    t.strip_prefix("java.lang.").unwrap_or(t)
}

fn is_primitive_name(t: &str) -> bool {
    matches!(
        norm_type(t),
        "int" | "long" | "short" | "byte" | "char" | "boolean" | "float" | "double" | "void"
    )
}

/// 由脚本数组元素推断组件类型，供 `array.getClass()` 构造真实的数组 Class。
/// 优先用创建时记录的组件类型；缺失时按元素推断，嵌套数组递归。
fn array_class_name(arr: &ArrayVal) -> String {
    if let Some(elem) = arr.elem_type() {
        return format!("{elem}[]");
    }
    format!("{}[]", infer_elem(&arr.borrow()).unwrap_or_else(|| "java.lang.Object".to_string()))
}

/// 按元素推断组件类型；空数组或类型不一致时回退 `java.lang.Object`。
pub(crate) fn infer_elem(items: &[Value]) -> Option<String> {
    let mut comp: Option<String> = None;
    for v in items.iter() {
        let n = match v {
            Value::Int(_) => "int".to_string(),
            Value::Byte(_) => "byte".to_string(),
            Value::Short(_) => "short".to_string(),
            Value::Long(_) => "long".to_string(),
            Value::Float(_) => "double".to_string(),
            Value::Float32(_) => "float".to_string(),
            Value::Char(_) => "char".to_string(),
            Value::Bool(_) => "boolean".to_string(),
            Value::Str(_) => "java.lang.String".to_string(),
            Value::Array(inner) => array_class_name(inner),
            _ => "java.lang.Object".to_string(),
        };
        match &comp {
            None => comp = Some(n),
            Some(c) if *c != n => return Some("java.lang.Object".to_string()),
            _ => {}
        }
    }
    comp
}


/// 把 `a.b.c` 形式的成员链拼成限定名，最左端不是标识符时返回 None。
fn dotted_path(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Var(v) => Some(v.clone()),
        Expr::Member(inner, name) => Some(format!("{}.{}", dotted_path(inner)?, name)),
        _ => None,
    }
}

/// 限定名/简单名的最左段，用于判断它是不是已绑定变量。
fn dotted_head(path: &str) -> &str {
    path.split('.').next().unwrap_or(path)
}

/// 嵌套类的外围类链：`A$B$C` → `[A$B$C, A$B, A]`。
fn enclosing_classes(name: &str) -> Vec<String> {
    let mut out = vec![name.to_string()];
    let mut cur = name;
    while let Some(i) = cur.rfind('$') {
        cur = &cur[..i];
        out.push(cur.to_string());
    }
    out
}

fn op_name(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::Eq => "==",
        BinOp::Ne => "!=",
        BinOp::Lt => "<",
        BinOp::Gt => ">",
        BinOp::Le => "<=",
        BinOp::Ge => ">=",
        BinOp::And => "&&",
        BinOp::Or => "||",
        BinOp::BitAnd => "&",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
        BinOp::ShrU => ">>>",
    }
}

/// 统一脚本错误格式：解析错误与 Java 异常原样保留，其余加 `EvalError: ` 前缀。
pub fn format_eval_error(msg: String) -> String {
    let first = msg.split('\n').next().unwrap_or("");
    if first.starts_with("Parse error")
        || first.starts_with("java.")
        || first.starts_with("EvalError: ")
    {
        msg
    } else {
        format!("EvalError: {msg}")
    }
}

/// `a.b.C` → `<root>/a/b/C.java`。
fn package_path(root: &Path, full_name: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    let mut segs: Vec<&str> = full_name.split('.').collect();
    let file = segs.pop().unwrap_or(full_name);
    for s in segs {
        p.push(s);
    }
    p.push(format!("{file}.java"));
    p
}

/// 取文件的 package 声明，并校验它出现在文件头部且只有一条。
fn scan_package(stmts: &[Stmt]) -> Result<Option<String>, String> {
    let mut pkg: Option<String> = None;
    for (i, s) in stmts.iter().enumerate() {
        if let Stmt::Package(name) = s {
            if pkg.is_some() {
                return Err("Parse error: duplicate package declaration".to_string());
            }
            if i != 0 {
                return Err(
                    "Parse error: package declaration must be the first statement".to_string()
                );
            }
            pkg = Some(name.clone());
        }
    }
    Ok(pkg)
}

#[cfg(test)]
mod package_tests {
    use super::*;

    #[test]
    fn parses_package_declaration() {
        let stmts = parser::parse("package a.b.c;\nclass Foo {}\n").unwrap();
        assert_eq!(scan_package(&stmts).unwrap().as_deref(), Some("a.b.c"));
    }

    #[test]
    fn package_must_be_the_first_statement() {
        let stmts = parser::parse("int x = 1;\npackage a.b;\n").unwrap();
        assert!(scan_package(&stmts).is_err());
    }

    #[test]
    fn duplicate_package_is_rejected() {
        let stmts = parser::parse("package a;\npackage b;\n").unwrap();
        assert!(scan_package(&stmts).is_err());
    }

    #[test]
    fn missing_semicolon_does_not_swallow_following_code() {
        assert!(parser::parse("package a.b\nclass Foo {}\n").is_err());
    }

    #[test]
    fn package_path_follows_directories() {
        let p = package_path(Path::new("root"), "a.b.Foo");
        assert_eq!(p, Path::new("root").join("a").join("b").join("Foo.java"));
    }
}

/// 脚本字符串内部表示里的保留区：第 15 平面专用区开头的 0x801 个码位。
///
/// 脚本字符串是 Rust 的 `str`（UTF-8），存不下单个 UTF-16 代理项码元；Java 的 `String`
/// 允许有（`"\uD800"`、`"😀".substring(0, 1)`）。约定：
/// - 孤立的代理项码元 S（0xD800..0xE000）存成码点 `SURR_BASE + (S - 0xD800)`；
/// - 字符串里真实的保留区码点 X 存成 `SURR_ESC` 后跟 X（`SURR_ESC` 自己也一样）；
/// - 代理对在进入内部表示时合并成一个码点。
///
/// 所有按码元计算的地方（`length` / `charAt` / 下标 / 比较 / 哈希）必须经 [`str_units`]；
/// 与 Java 交换字符串必须经 [`crate::java::get_string`] / [`crate::java::new_string`]。
pub(crate) const SURR_BASE: u32 = 0xF_0000;
pub(crate) const SURR_ESC: u32 = SURR_BASE + 0x800;

#[inline]
pub(crate) fn in_reserved(cp: u32) -> bool {
    (SURR_BASE..=SURR_ESC).contains(&cp)
}

/// 码点 → 内部表示。
pub(crate) fn push_code_point(out: &mut String, cp: u32) {
    if in_reserved(cp) {
        out.push(char::from_u32(SURR_ESC).unwrap());
    }
    match char::from_u32(cp) {
        Some(c) => out.push(c),
        None => out.push('\u{FFFD}'),
    }
}

/// 单个 UTF-16 码元 → 内部表示，代理项存成标记码点（不配对，配对见 [`encode_units`]）。
pub(crate) fn push_unit(out: &mut String, unit: u16) {
    if (0xD800..0xE000).contains(&unit) {
        // 标记码点本身就在保留区里，不能再加转义前缀。
        out.push(char::from_u32(SURR_BASE + (unit as u32 - 0xD800)).unwrap());
        return;
    }
    push_code_point(out, unit as u32);
}

/// UTF-16 码元序列 → 内部表示，代理对合并成码点。
pub(crate) fn encode_units(units: &[u16]) -> String {
    let mut out = String::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let hi = units[i];
        if (0xD800..0xDC00).contains(&hi) {
            if let Some(&lo) = units.get(i + 1) {
                if (0xDC00..0xE000).contains(&lo) {
                    let cp = 0x10000 + (((hi - 0xD800) as u32) << 10) | (lo - 0xDC00) as u32;
                    push_code_point(&mut out, cp);
                    i += 2;
                    continue;
                }
            }
        }
        push_unit(&mut out, hi);
        i += 1;
    }
    out
}

/// UTF-16 码元个数（Java `String.length()`）。ASCII 直接取字节数，不分配。
pub(crate) fn str_len(s: &str) -> usize {
    if s.is_ascii() {
        return s.len();
    }
    let mut n = 0usize;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        let cp = str_next_unit_cp(&mut it, c);
        n += if cp <= 0xFFFF { 1 } else { 2 };
    }
    n
}

/// 内部表示里下一个逻辑单元的码点：标记码点还原成它代表的码元 / 代理对起点。
fn str_next_unit_cp<I: Iterator<Item = char>>(it: &mut std::iter::Peekable<I>, c: char) -> u32 {
    let mut cp = c as u32;
    if in_reserved(cp) {
        if cp == SURR_ESC && it.peek().copied().is_some_and(|n| in_reserved(n as u32)) {
            cp = it.next().unwrap() as u32;
        } else {
            cp = 0xD800 + (cp - SURR_BASE);
        }
    }
    cp
}

/// 第 `i` 个 UTF-16 码元（0 起），越界返回 `None`。ASCII 直接按字节取，不分配。
pub(crate) fn str_unit_at(s: &str, i: usize) -> Option<u16> {
    if s.is_ascii() {
        return s.as_bytes().get(i).map(|&b| b as u16);
    }
    let mut k = 0usize;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        let cp = str_next_unit_cp(&mut it, c);
        if cp <= 0xFFFF {
            if k == i {
                return Some(cp as u16);
            }
            k += 1;
        } else {
            let cp = cp - 0x10000;
            if k == i {
                return Some((0xD800 + (cp >> 10)) as u16);
            }
            if k + 1 == i {
                return Some((0xDC00 + (cp & 0x3FF)) as u16);
            }
            k += 2;
        }
    }
    None
}

/// 内部表示 → UTF-16 码元。
pub(crate) fn str_units(s: &str) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        let mut cp = c as u32;
        if in_reserved(cp) {
            if cp == SURR_ESC && it.peek().copied().is_some_and(|n| in_reserved(n as u32)) {
                cp = it.next().unwrap() as u32;
            } else {
                cp = 0xD800 + (cp - SURR_BASE);
            }
        }
        if cp <= 0xFFFF {
            out.push(cp as u16);
        } else {
            let v = cp - 0x10000;
            out.push((0xD800 | (v >> 10)) as u16);
            out.push((0xDC00 | (v & 0x3FF)) as u16);
        }
    }
    out
}

/// 拼接两段内部表示。左半截以高代理项标记结尾、右半截以低代理项标记开头时合并成一个
/// 码点：Java 里 `"😀".substring(0, 1) + "😀".substring(1)` 得回原字符串。
pub(crate) fn concat_str(a: &str, b: &str) -> String {
    let hi = a.chars().next_back().map(|c| c as u32);
    let lo = b.chars().next().map(|c| c as u32);
    if let Some((h, l)) = hi.zip(lo) {
        let mid = SURR_BASE + 0x400;
        if (SURR_BASE..mid).contains(&h) && (mid..SURR_ESC).contains(&l) {
            let cp = 0x10000 + (((h - SURR_BASE) as u32) << 10) | (l - mid);
            // 标记码点在第 15 平面，UTF-8 编码固定 4 字节。
            let mut out = String::with_capacity(a.len() + b.len());
            out.push_str(&a[..a.len() - 4]);
            push_code_point(&mut out, cp);
            out.push_str(&b[4..]);
            return out;
        }
    }
    format!("{a}{b}")
}

/// 给宿主看的文本：标记码点在显示层没有对应字形，还原成替换字符，转义前缀去掉。
pub(crate) fn display_text(s: &str) -> String {
    if !s.chars().any(|c| in_reserved(c as u32)) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        let cp = c as u32;
        if !in_reserved(cp) {
            out.push(c);
        } else if cp == SURR_ESC && it.peek().copied().is_some_and(|n| in_reserved(n as u32)) {
            out.push(it.next().unwrap());
        } else {
            out.push('\u{FFFD}');
        }
    }
    out
}

/// 把 Java 的 16 位 char 转成文本（内部表示）。
///
/// 孤立代理项存成标记码点：`"" + c` 的长度仍是 1，与 Java 一致；
/// 显示时由 [`display_text`] 换成替换字符。
fn char_text(c: u16) -> String {
    let mut out = String::new();
    push_unit(&mut out, c);
    out
}

/// display 的递归深度上限：自引用数组（`a[0] = a; print(a)`）会无限递归，
/// Rust 栈溢出不可被 catch_unwind 捕获，直接 SIGSEGV 杀死宿主进程。
/// Java 自身的 `AbstractCollection.toString` 遇环会输出 `(this ...)`，
/// 这里超限输出 `[...]`，语义等价。
const MAX_DISPLAY_DEPTH: usize = 16;

/// 一趟统计帧内绑定：每个代理 id 在帧里出现几次（`proxy_held_outside` 要扣掉这些引用），
/// 以及每个裸闭包（按 `Rc` 地址）在帧里出现几次。
fn count_frame_bindings(s: &Scope) -> (HashMap<usize, usize>, HashMap<usize, usize>) {
    let mut in_frame = HashMap::new();
    let mut bare = HashMap::new();
    for (_, v) in s.entries() {
        match v {
            Value::Obj(g) => {
                if let Some(id) = g.proxy_id() {
                    *in_frame.entry(id).or_default() += 1;
                }
            }
            Value::Lambda(x) => *bare.entry(Rc::as_ptr(x) as usize).or_default() += 1,
            _ => {}
        }
    }
    (in_frame, bare)
}

/// `ids` 里哪些代理对象被帧外的变量持有。
fn escaped_proxies(
    s: &Scope,
    ids: &HashSet<usize>,
    in_frame: &HashMap<usize, usize>,
) -> HashSet<usize> {
    let mut out = HashSet::new();
    for (_, v) in s.entries() {
        if let Value::Obj(g) = v {
            if let Some(id) = g.proxy_id() {
                if ids.contains(&id) && g.proxy_held_outside(in_frame.get(&id).copied().unwrap_or(0)) {
                    out.insert(id);
                }
            }
        }
    }
    out
}

fn display(env: &mut JNIEnv, v: &Value) -> String {
    display_at(env, v, 0)
}

fn display_at(env: &mut JNIEnv, v: &Value, depth: usize) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) | Value::Byte(i) | Value::Short(i) => i.to_string(),
        Value::Long(i) => i.to_string(),
        Value::Float(f) => fmt_float(*f),
        Value::Float32(f) => fmt_float32(*f),
        Value::Str(s) => s.to_string(),
        Value::Char(c) => char_text(*c),
        Value::Array(items) => {
            if depth >= MAX_DISPLAY_DEPTH {
                return "[...]".to_string();
            }
            let items = items.borrow();
            let parts: Vec<String> = items.iter().map(|x| display_at(env, x, depth + 1)).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Obj(_) => java::to_string_value(env, v),
        Value::ScriptObj(rc) => {
            let (class, name) = {
                let b = rc.borrow();
                // `__name` 只属于枚举常量（初始化时与 `__ordinal` 一起写入）。
                // 普通脚本对象即使手工设了 `__name` 字段，也按 Java 的默认 `Class@hash` 显示。
                let name = if b.fields.contains_key("__ordinal") {
                    b.fields.get("__name").cloned()
                } else {
                    None
                };
                (b.class.clone(), name)
            };
            if class == SCRIPT_THIS {
                return "script".to_string();
            }
            match name {
                Some(Value::Str(s)) => s.to_string(),
                _ => format!("{}@{:x}", class, Rc::as_ptr(rc) as usize),
            }
        }
        Value::ClassRef(n) => format!("class {n}"),
        // 与成员调用 `toString()` 同源，对齐 bsh 的 `BshLambda.toString()`。
        Value::Lambda(c) => lambda_text(c),
        Value::MethodRef(_, n) => format!("<method ref: {n}>"),
    }
}

/// `bsh.BshLambda.toString()` 是 `<lambda: (p1,p2)>`，这里保持一致。
fn lambda_text(c: &Rc<Closure>) -> String {
    let params: Vec<&str> = c.params.iter().map(|p| &*p.name).collect();
    format!("<lambda: ({})>", params.join(","))
}

fn eq_values(env: &mut JNIEnv, l: &Value, r: &Value) -> bool {
    match (l, r) {
        (Value::Null, Value::Null) => true,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Char(a), Value::Char(b)) => a == b,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Obj(a), Value::Obj(b)) => java::same_object(env, a, b),
        (Value::Array(a), Value::Array(b)) => Rc::ptr_eq(a, b),
        (Value::ScriptObj(a), Value::ScriptObj(b)) => Rc::ptr_eq(a, b),
        (Value::Lambda(a), Value::Lambda(b)) => Rc::ptr_eq(a, b),
        (Value::ClassRef(a), Value::ClassRef(b)) => a == b,
        (Value::MethodRef(ta, na), Value::MethodRef(tb, nb)) => na == nb && eq_values(env, ta, tb),
        (Value::Char(_), Value::Str(_)) | (Value::Str(_), Value::Char(_)) => false,
        // 整数（int/long）按位精确比较，避免落进 f64 后超过 2^53 丢精度。
        (Value::Int(a) | Value::Long(a) | Value::Byte(a) | Value::Short(a), Value::Int(b) | Value::Long(b) | Value::Byte(b) | Value::Short(b)) => a == b,
        (a, b) => match (as_f64(a), as_f64(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

/// Java 风格的字符串哈希，用于 record 的 hashCode。
fn string_hash(s: &str) -> i64 {
    let mut h: i32 = 0;
    for unit in str_units(s) {
        h = h.wrapping_mul(31).wrapping_add(unit as i32);
    }
    h as i64
}

/// catch 类型匹配：有真实异常对象时用 Java 的 isInstance 语义，
/// 否则退化为按消息文本匹配（脚本 `throw` 字符串等场景）。
fn catch_matches(env: &mut JNIEnv, types: &[String], exc: &Value, msg: &str) -> bool {
    if types.is_empty() {
        return true;
    }
    if matches!(exc, Value::Obj(_)) {
        return types.iter().any(|t| java::is_instance(env, exc, t));
    }
    for t in types {
        let simple = t.rsplit('.').next().unwrap_or(t.as_str());
        if matches!(
            simple,
            "Throwable" | "Exception" | "RuntimeException" | "Error"
        ) {
            return true;
        }
        if msg.contains(simple) || msg.contains(t.as_str()) {
            return true;
        }
    }
    false
}

/// 从错误文本里取出异常类名与消息，形如 `java.lang.ArithmeticException: / by zero`。
fn split_exception(msg: &str) -> Option<(&str, &str)> {
    let (head, rest) = msg.split_once(": ")?;
    let looks_like_class = head
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '$');
    if looks_like_class
        && (head.ends_with("Exception") || head.ends_with("Error") || head.ends_with("Throwable"))
    {
        Some((head, rest))
    } else {
        None
    }
}

/// 没有挂起对象时，按错误文本合成一个异常对象，供 catch 绑定。
fn synth_throwable(env: &mut JNIEnv, msg: &str) -> Option<Value> {
    let (class, text) = split_exception(msg).unwrap_or(("java.lang.RuntimeException", msg));
    let made = java::new_instance(env, class, &[Value::Str(text.to_string().into())])
        .ok()
        .or_else(|| {
            java::new_instance(env, "java.lang.RuntimeException", &[Value::Str(msg.to_string().into())])
                .ok()
        });
    // 合成过程中可能又产生内部异常，清掉避免被后续 catch 误用。
    java::clear_throwable();
    made
}

fn arity_ok(nparams: usize, varargs: bool, nargs: usize) -> bool {
    if varargs {
        nargs + 1 >= nparams
    } else {
        nargs == nparams
    }
}

fn raw_simple(raw: &str) -> &str {
    raw.rsplit('.').next().unwrap_or(raw)
}

/// 把类型引用还原成 Java 里的名字，例如 `int[]`、`java.util.List`。
fn type_ref_name(t: &TypeRef) -> String {
    let mut s = t.raw.clone();
    for _ in 0..t.dims {
        s.push_str("[]");
    }
    s
}

fn is_primitive_type(name: &str) -> bool {
    matches!(
        name,
        "int" | "long" | "short" | "byte" | "char" | "boolean" | "float" | "double" | "void"
    )
}

/// Java 的隐式窄化（复合赋值、三目赋值）：浮点结果转回声明的整型时按 Java 的
/// 转换规则截断——向零取整，超范围饱和，NaN 为 0；`int x = 1; x += 0.5` 才能得到 1。
fn narrow_numeric(ty: &TypeRef, v: Value) -> Value {
    if ty.dims > 0 {
        return v;
    }
    if let Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) = &v {
        // 整数结果同样按目标宽度截断：`byte b = 1; b *= 300;` 得 44。
        let i = *i;
        return match raw_simple(&ty.raw) {
            "short" => Value::Short(i as i16 as i64),
            "byte" => Value::Byte(i as i8 as i64),
            "char" => Value::Char(i as u16),
            _ => v,
        };
    }
    let f = match &v {
        Value::Float(f) => *f,
        Value::Float32(f) => *f as f64,
        _ => return v,
    };
    // double → int / long 的饱和截断（Rust 的 as 语义与 Java 一致）。
    match raw_simple(&ty.raw) {
        "int" => Value::Int(f as i32 as i64),
        "long" => Value::Long(f as i64),
        "short" => Value::Short(f as i32 as i16 as i64),
        "byte" => Value::Byte(f as i32 as i8 as i64),
        "char" => Value::Char(f as i32 as u16),
        "float" => Value::Float32(f as f32),
        _ => v,
    }
}

/// 声明期类型对齐：让变量的运行时类型与声明的数值类型一致。
/// - 拓宽：`long x = 5;` → long，`double d = 1;` → double
/// - 窄化：`int x = 5L;` → int，但只在值能无损放下时收窄，超出范围保持 long 以免静默丢数据
fn coerce_decl(ty: &TypeRef, v: Value) -> Value {
    if ty.dims > 0 {
        // 字面量数组按声明类型补组件标记：`int[] a = {1,2,3}` 要和
        // `new int[]{1,2,3}` 行为一致——数组协变检查、varargs 整传都依赖标记。
        // 已有标记（`new T[]{...}`）的不覆盖。
        if let Value::Array(a) = &v {
            if a.elem_type().is_none() {
                let comp = type_ref_name(&TypeRef {
                    raw: ty.raw.clone(),
                    args: ty.args.clone(),
                    dims: ty.dims - 1,
                });
                label_array(&v, &comp);
            }
        }
        return v;
    }
    // 整型窄化共用：值在目标范围内才收窄。
    let narrow = |i: i64, lo: i64, hi: i64| {
        if i >= lo && i <= hi {
            Value::Int(i)
        } else {
            Value::Long(i)
        }
    };
    match raw_simple(&ty.raw) {
        "long" => match v {
            Value::Int(i) => Value::Long(i),
            Value::Char(c) => Value::Long(c as i64),
            other => other,
        },
        "int" => match v {
            Value::Long(i) => narrow(i, i32::MIN as i64, i32::MAX as i64),
            Value::Char(c) => Value::Int(c as i64),
            other => other,
        },
        "short" => match v {
            Value::Long(i) => narrow(i, i16::MIN as i64, i16::MAX as i64),
            Value::Char(c) => narrow(c as i64, i16::MIN as i64, i16::MAX as i64),
            Value::Int(i) | Value::Byte(i) => Value::Short(i as i16 as i64),
            other => other,
        },
        "byte" => match v {
            Value::Long(i) => narrow(i, i8::MIN as i64, i8::MAX as i64),
            Value::Char(c) => narrow(c as i64, i8::MIN as i64, i8::MAX as i64),
            Value::Int(i) | Value::Short(i) => Value::Byte(i as i8 as i64),
            other => other,
        },
        "char" => match v {
            // char 是无符号 16 位：能放进 u16 的非负整数都转，代理项也原样保留。
            Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) if (0..=u16::MAX as i64).contains(&i) => {
                Value::Char(i as u16)
            }
            other => other,
        },
        "float" => match v {
            Value::Float(f) => Value::Float32(f as f32),
            Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Value::Float32(i as f32),
            Value::Char(c) => Value::Float32(c as i64 as f32),
            other => other,
        },
        "double" => match v {
            Value::Float32(f) => Value::Float(f as f64),
            Value::Int(i) | Value::Long(i) | Value::Byte(i) | Value::Short(i) => Value::Float(i as f64),
            Value::Char(c) => Value::Float(c as i64 as f64),
            other => other,
        },
        _ => v,
    }
}

/// 形参签名相同即视为同一重载（后定义者覆盖前者）。
fn same_signature(a: &FuncDef, b: &FuncDef) -> bool {
    a.varargs == b.varargs
        && a.params.len() == b.params.len()
        && a.params
            .iter()
            .zip(b.params.iter())
            .all(|(x, y)| x.ty.raw == y.ty.raw && x.ty.dims == y.ty.dims)
}

/// 赋值目标里**已求值**的子表达式。
/// Java 的求值顺序要求左值（base、下标、receiver）先于右值完整求出，
/// 缓存起来供 OpAssign 读改写共用，避免下标被求值两次。
enum LvalParts {
    /// 无运行时子表达式（`Var`、`super.x`、纯静态访问）。
    None,
    /// `base[idx]` 的 base 与下标。
    Index(Value, i64),
    /// 成员访问的 receiver。
    Recv(Value),
}

fn bind_params(scope: &mut ScopeMap, params: &[Param], varargs: bool, args: &[Value]) {
    if varargs {
        let fixed = params.len().saturating_sub(1);
        for (i, p) in params.iter().enumerate() {
            if i < fixed {
                scope.insert_typed(
                    p.name.clone(),
                    &p.ty,
                    args.get(i).cloned().unwrap_or(Value::Null),
                );
            } else {
                let elem = type_ref_name(&p.ty);
                // 与 score_call 的整传加分对应：实参恰好补齐且末位已是同元素类型的
                // 数组时整体传入，不再重包（对齐 Java varargs：`sum(intArray)` 时
                // 形参就是该数组本身；`Object...` 形参接受任意引用型数组整传，
                // 但 `f(int[])` 仍按单元素包装，与 Java 一致）。
                let passthrough = args.len() == fixed + 1
                    && match &args[fixed] {
                        Value::Array(rc) => match rc.elem_type() {
                            Some(t) => {
                                t == elem
                                    || (elem == "Object" && !is_primitive_type(&t))
                            }
                            None => false,
                        },
                        _ => false,
                    };
                if passthrough {
                    scope.insert_typed_rc(p.name.clone(), p.ty.clone(),args[fixed].clone());
                } else {
                    let rest: Vec<Value> = args.iter().skip(fixed).cloned().collect();
                    scope.insert_typed_rc(p.name.clone(), p.ty.clone(),Value::Array(ArrayVal::typed(rest, &elem)));
                }
            }
        }
    } else {
        for (i, p) in params.iter().enumerate() {
            scope.insert_typed_rc(p.name.clone(), p.ty.clone(),args.get(i).cloned().unwrap_or(Value::Null));
        }
    }
}

fn classify(flow: Flow, label: Option<&str>) -> LoopAction {
    match flow {
        Flow::Normal => LoopAction::Next,
        Flow::Continue(None) => LoopAction::Next,
        Flow::Continue(Some(l)) => {
            if Some(l.as_str()) == label {
                LoopAction::Next
            } else {
                LoopAction::Propagate(Flow::Continue(Some(l)))
            }
        }
        Flow::Break(None) => LoopAction::Break,
        Flow::Break(Some(l)) => {
            if Some(l.as_str()) == label {
                LoopAction::Break
            } else {
                LoopAction::Propagate(Flow::Break(Some(l)))
            }
        }
        Flow::Return(v) => LoopAction::Return(v),
        Flow::Yield(v) => LoopAction::Propagate(Flow::Yield(v)),
    }
}

fn default_value(elem_type: &str) -> Value {
    match elem_type {
        "int" => Value::Int(0),
        "short" => Value::Short(0),
        "byte" => Value::Byte(0),
        "long" => Value::Long(0),
        "float" => Value::Float32(0.0),
        "double" => Value::Float(0.0),
        "boolean" => Value::Bool(false),
        "char" => Value::Char(0),
        _ => Value::Null,
    }
}

/// 字段的隐式默认值：基本类型给零值，数组和引用类型给 `null`。
fn field_default(ty: &TypeRef) -> Value {
    if ty.dims > 0 {
        Value::Null
    } else {
        default_value(&ty.raw)
    }
}

/// 按已给出长度的维度逐层构造数组。
///
/// `total` 是声明里的总维数（含没给长度的维度）：`new int[3][]` 的
/// `lens` 只有 `[3]`，但类型仍是 `int[][]`，元素是 `null` 而不是 `0`。
fn build_array_dims(lens: &[usize], elem_type: &str, total: usize) -> Value {
    let n = lens[0];
    let comp = format!("{elem_type}{}", "[]".repeat(total.saturating_sub(1)));
    if lens.len() == 1 {
        // 后面还有没给长度的维度时，这一层是引用数组，元素默认 null。
        let fill = if total == 1 {
            default_value(elem_type)
        } else {
            Value::Null
        };
        Value::Array(ArrayVal::typed(vec![fill; n], &comp))
    } else {
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            items.push(build_array_dims(&lens[1..], elem_type, total - 1));
        }
        Value::Array(ArrayVal::typed(items, &comp))
    }
}

/// 给数组字面量补上组件类型，嵌套数组按 `T[][]` → `T[]` → `T` 逐层收敛。
fn label_array(v: &Value, comp: &str) {
    if let Value::Array(a) = v {
        a.set_elem(comp);
        // 往里走一层，组件类型就少一维：`int[][]` 外层组件是 `int[]`，内层才是 `int`。
        let inner = comp.strip_suffix("[]").unwrap_or(comp);
        for it in a.borrow().iter() {
            label_array(it, inner);
        }
    }
}

fn arg_str(env: &mut JNIEnv, args: &[Value], i: usize, ctx: &str) -> Result<String, String> {
    args.get(i)
        .map(|v| match v {
            Value::Str(x) => x.to_string(),
            other => display(env, other),
        })
        .ok_or_else(|| format!("{ctx}: missing argument"))
}

/// 有符号整数实参；需要按 Java 语义识别负索引的地方用它，不能静默夹取。
fn arg_i64(args: &[Value], i: usize, ctx: &str) -> Result<i64, String> {
    args.get(i)
        .and_then(as_int)
        .ok_or_else(|| format!("{ctx}: missing integer argument"))
}

// ---------------------------------------------------------------- Session

thread_local! {
    /// 钩子里丢闭包 → 丢帧 → 丢别的代理 → 再进钩子；重入时先记下，外层收尾时再处理。
    static PROXY_HOOK_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static PROXY_HOOK_QUEUE: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// 某个 lambda 代理已交给 Java（实参 / 字段 / 数组元素 / 注册表 / 回传宿主），
/// 之后即使 Rust 侧不再持有它，闭包也保留到会话结束。没有会话时什么也不做。
pub fn pin_lambda(id: usize) {
    let ptr = SESSION_PTR.with(|p| p.get());
    if !ptr.is_null() {
        // SAFETY: 与 register_lambda_current 相同的前提：指针只在同一线程、
        // 持有 &mut Session 的守卫存活期间有效。
        unsafe {
            (*ptr).pinned_lambdas.insert(id);
        }
    }
}

/// lambda 代理的最后一个 Rust `Value` 被释放。只在会话的脚本线程上、会话仍登记在
/// `SESSION_PTR` 时生效，其他线程或没有会话时什么也不做。
pub fn proxy_handle_dropped(id: usize) {
    let ptr = SESSION_PTR.with(|p| p.get());
    if ptr.is_null() || PROXY_HOOK_ACTIVE.with(|a| a.get()) {
        // 会话正在销毁或没有会话：整个表都要没了，不用管。重入：排到外层收尾后处理。
        if !ptr.is_null() {
            PROXY_HOOK_QUEUE.with(|q| q.borrow_mut().push(id));
        }
        return;
    }
    PROXY_HOOK_ACTIVE.with(|a| a.set(true));
    // 先把表项取出来，再在借用之外丢掉：丢闭包会丢帧里的代理，可能再触发钩子。
    let removed = unsafe { (*ptr).take_releasable_lambda(id) };
    drop(removed);
    loop {
        let Some(next) = PROXY_HOOK_QUEUE.with(|q| q.borrow_mut().pop()) else {
            break;
        };
        let removed = unsafe { (*ptr).take_releasable_lambda(next) };
        drop(removed);
    }
    PROXY_HOOK_ACTIVE.with(|a| a.set(false));
}

/// 会话即将销毁：清掉线程登记，之后释放值触发的钩子直接空操作，不会碰悬空的指针。
pub fn clear_current_session_ptr() {
    SESSION_PTR.with(|p| p.set(std::ptr::null_mut()));
}

impl Session {
    pub fn new(host: GlobalRef, key: i64) -> Session {
        Session {
            host,
            key,
            probe_hooks: false,
            scopes: vec![new_scope()],
            loop_snaps: Vec::new(),
            funcs: HashMap::new(),
            host_funcs: HashMap::new(),
            imports: HashMap::new(),
            wildcards: Vec::new(),
            static_imports: Vec::new(),
            classes: HashMap::new(),
            resolved_names: HashMap::new(),
            shadowed_names: HashMap::new(),
            this_stack: Vec::new(),
            scope_floors: Vec::new(),
            class_stack: Vec::new(),
            class_exists: HashMap::new(),
            block_lines: HashMap::new(),
            last_value: Value::Null,
            depth: 0,
            lambdas: HashMap::new(),
            pinned_lambdas: HashSet::new(),
            anon_live: HashMap::new(),
            java_super_names: HashMap::new(),
            next_lambda_id: 0,
            script_this: Rc::new(RefCell::new(ScriptInstance {
                class: SCRIPT_THIS.to_string(),
                fields: HashMap::new(),
                java_handle: None,
            })),
            package: None,
            script_root: None,
            source_path: None,
            loaded: HashSet::new(),
            loading: HashSet::new(),
            pending_out: String::new(),
            last_flush: std::time::Instant::now(),
            destroyed: std::sync::atomic::AtomicBool::new(false),
            run_depth: 0,
            global_floor: 0,
            active_entries: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// 会话在 Java 侧的唯一键（见 [`Session::key`]）。
    pub fn key(&self) -> i64 {
        self.key
    }

    /// 一个 JNI 入口开始访问该会话。
    pub fn entry_entered(&self) {
        self.active_entries
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// 一个 JNI 入口结束访问；返回 `true` 表示会话已销毁且这是最后一个入口，
    /// 调用方负责释放会话内存。
    pub fn entry_left(&self) -> bool {
        let last = self
            .active_entries
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1;
        last && self.is_closed()
    }

    /// 会话已被宿主销毁。之后的脚本调用一律停止，不再执行用户代码。
    pub fn is_closed(&self) -> bool {
        self.destroyed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 标记会话已销毁。
    pub fn mark_destroyed(&self) {
        self.destroyed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// 是否仍有 JNI 入口（含挂起中的线程）在访问该会话。
    pub fn has_active_entries(&self) -> bool {
        self.active_entries.load(std::sync::atomic::Ordering::SeqCst) != 0
    }

    pub fn host(&self) -> &GlobalRef {
        &self.host
    }

    /// 摘走当前线程的调用帧，只把顶层（全局）作用域留在会话里。
    ///
    /// 作用域栈、`this` 栈、类栈描述的是「当前线程正在执行到哪」，
    /// 不是会话级数据。脚本线程在 Java 阻塞调用期间（网络读写、等 UI 线程）
    /// 会让出闸门，此时别的线程会进入同一个会话；若不把本线程的帧摘走，
    /// 两边的帧就会交错在同一个 `scopes` 里，恢复后局部变量「消失」，
    /// 表现为 `未定义的变量: xxx`。
    pub fn suspend_frames(&mut self, session: i64) -> Box<ThreadFrames> {
        let scopes = if self.scopes.is_empty() {
            self.scopes.push(new_scope());
            Vec::new()
        } else {
            self.scopes.split_off(1)
        };
        Box::new(ThreadFrames {
            session,
            thread: std::thread::current().id(),
            scopes,
            scope_floors: std::mem::take(&mut self.scope_floors),
            this_stack: std::mem::take(&mut self.this_stack),
            class_stack: std::mem::take(&mut self.class_stack),
            last_value: std::mem::replace(&mut self.last_value, Value::Null),
            depth: std::mem::replace(&mut self.depth, 0),
            package: std::mem::take(&mut self.package),
            source_path: std::mem::take(&mut self.source_path),
            script_root: std::mem::take(&mut self.script_root),
            loaded: std::mem::take(&mut self.loaded),
            loading: std::mem::take(&mut self.loading),
            pending_out: std::mem::take(&mut self.pending_out),
        })
    }

    /// 挂起结束后把调用帧接回去。
    ///
    /// 顶层作用域沿用会话里的那一份，这样挂起期间别的线程写入的全局变量不会丢。
    pub fn resume_frames(&mut self, frames: Box<ThreadFrames>) {
        let ThreadFrames {
            scopes,
            scope_floors,
            this_stack,
            class_stack,
            last_value,
            depth,
            package,
            source_path,
            script_root,
            loaded,
            loading,
            pending_out,
            ..
        } = *frames;
        if self.scopes.is_empty() {
            self.scopes.push(new_scope());
        }
        self.scopes.extend(scopes);
        self.scope_floors = scope_floors;
        self.this_stack = this_stack;
        self.class_stack = class_stack;
        self.last_value = last_value;
        self.depth = depth;
        self.package = package;
        self.source_path = source_path;
        self.script_root = script_root;
        self.loaded = loaded;
        self.loading = loading;
        // 挂起期间别的线程往会话缓冲里写的输出（如 UI 线程回调里的 print）要接在
        // 本线程挂起前的输出后面，不能被本线程的缓冲覆盖掉。
        let mut pending = pending_out;
        pending.push_str(&self.pending_out);
        self.pending_out = pending;
    }

    /// 脚本执行中途 panic（被 JNI 入口的 `catch_unwind` 接住）后复位执行状态。
    ///
    /// `this_stack.push` → `exec_list` → `pop()` 没有 Drop 守卫，panic 后 `this_stack`、
    /// `depth`、`scopes`、`scope_floors`、`run_depth`、`loading` 都会残留：`depth` 每次
    /// 泄漏会让若干次后误报 call depth exceeded，`loading` 残留会让类加载误报循环依赖。
    /// 顶层作用域（全局变量）保留；其他线程挂起期间摘走的帧不在这里，不受影响。
    ///
    /// panic 可能发生在任何两条语句之间，线程 / 会话上留着几样「进行中」的状态，
    /// 它们不随作用域一起复位，必须在这里逐个收尾：
    /// - 攒着的标准输出：不冲掉的话 panic 前的 print 全部丢失；
    /// - `LAST_THROWABLE`：上一次 Java 调用失败留下的异常实体会被下一个 catch 错绑；
    /// - `PROXY_HOOK_ACTIVE`：钩子链中途 panic 后一直是 true，之后的代理释放全被塞进队列不再处理。
    pub fn reset_after_panic(&mut self, env: &mut JNIEnv) {
        self.flush_out(env);
        java::clear_throwable();
        PROXY_HOOK_ACTIVE.with(|c| c.set(false));
        if self.scopes.is_empty() {
            self.scopes.push(new_scope());
        }
        self.pop_scopes_to(1, None);
        self.scope_floors.clear();
        self.this_stack.clear();
        self.class_stack.clear();
        self.depth = 0;
        self.run_depth = 0;
        self.global_floor = 0;
        self.loading.clear();
    }

    /// 宿主注入的全局变量：同时写入顶层作用域与脚本自身对象，
    /// 使 `context` 与 `this.context` 都能读到（与 BeanShell 的 `interpreter.set` 一致）。
    pub fn set_global(&mut self, name: &str, v: Value) {
        if let Some(mut scope) = self.scopes.first_mut().map(|s| s.borrow_mut()) {
            scope.insert(name.to_string(), v.clone());
        }
        self.script_this
            .borrow_mut()
            .fields
            .insert(name.to_string(), v);
    }

    /// 宿主注入的顶层函数：脚本里可直接按名字调用，等价于 `receiver.method(args)`。
    pub fn define_host_func(&mut self, name: String, receiver: Value, method: String) {
        self.host_funcs.insert(name, (receiver, method));
    }

    /// 顶层是否存在同名函数（脚本函数或宿主函数）。
    pub fn has_function(&self, name: &str) -> bool {
        self.funcs.contains_key(name) || self.host_funcs.contains_key(name)
    }

    /// 供 JNI 回调：按名字调用顶层函数，返回值原样交给 Java。
    ///
    /// 找不到函数时返回带 `没有函数` 前缀的错误，供调用方与「执行失败」区分。
    pub fn call_function(
        &mut self,
        env: &mut JNIEnv,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        if self.funcs.contains_key(name) {
            if let Some(f) = self.find_func(env, name, vals) {
                // 宿主经 JNI 直接调用顶层函数（插件菜单「重跑」）不经过 run_file，
                // 此时 this_stack 为空；顶层函数的 `this` 应指向脚本对象自身，
                // 不补的话函数体里的 `this.getInterface(...)` 会报
                // "this is only available at script top level or in instance members"。
                let pushed = self.this_stack.is_empty();
                if pushed {
                    self.this_stack.push(Value::ScriptObj(self.script_this.clone()));
                }
                let saved_floor = self.global_floor;
                self.global_floor = self.scopes.len();
                let r = self.exec_func(env, &f, vals);
                self.global_floor = saved_floor;
                if pushed {
                    self.this_stack.pop();
                    // 宿主入口：脚本里攒批的 print 要在返回前吐给宿主，
                    // 否则「重跑」时看不到任何输出（run_file 在 1325 行有同样处理）。
                    self.flush_out(env);
                }
                return r;
            }
        }
        if let Some((receiver, method)) = self.host_funcs.get(name).cloned() {
            return java::invoke(env, &receiver, &method, vals);
        }
        Err(format!("No such function: {name}"))
    }

    pub fn run(&mut self, env: &mut JNIEnv, src: &str) -> Result<(), String> {
        self.run_file(env, src, None, None)
    }

    /// 执行一个脚本文件。
    ///
    /// `path` 是该文件的绝对路径，`root` 是脚本根目录：声明了 `package a.b;`
    /// 的文件位于 `<root>/a/b/Xxx.java`，引用同包类型时按这个布局去磁盘加载。
    pub fn run_file(
        &mut self,
        env: &mut JNIEnv,
        src: &str,
        path: Option<PathBuf>,
        root: Option<PathBuf>,
    ) -> Result<(), String> {
        // 深度上限检查必须在保存状态之前：超限走的也是提前返回，
        // 放在后面会把下面 take 走的 package / loaded / loading 丢掉。
        if self.run_depth >= MAX_SOURCE_DEPTH {
            return Err("java.lang.StackOverflowError: nested eval/source depth exceeded".to_string());
        }
        // 脚本内 this.eval(...) 会重入到这里。内层只借用会话，package / loaded 等
        // 「当前脚本」状态必须隔离并在退出时还原，否则外层脚本在 eval 之后
        // package 变成 None、已加载的类被清空，按需加载同包类会找不到。
        let saved = if self.run_depth > 0 {
            Some((
                self.package.take(),
                self.source_path.take(),
                std::mem::take(&mut self.loaded),
                std::mem::take(&mut self.loading),
            ))
        } else {
            None
        };
        // 脚本内嵌套 eval / source 每层都要走解析、类型检查和执行，原生栈开销远大于
        // 普通函数调用，MAX_DEPTH 拦不住（真机 500 层以内就溢出）。超过这个层数直接
        // 报错，避免原生栈溢出后 SIGSEGV（catch_unwind 拦不住）。
        //
        // 深度与 global_floor 都按「进入前的值」还原，不做加减：
        // 回调线程 panic 时 reset_after_panic 会把会话上的计数清零，正在挂起的
        // 线程恢复后若再做减法就会下溢，之后每一次 eval 都误报超限。
        // global_floor 由 run_file_inner 按本次 eval 的栈深覆盖，不还原的话
        // 外层后续的函数调用就能沿作用域链读到调用方的局部变量。
        let saved_depth = self.run_depth;
        let saved_floor = self.global_floor;
        self.run_depth += 1;
        let r = self.run_file_inner(env, src, path, root);
        self.run_depth = saved_depth;
        self.global_floor = saved_floor;
        if let Some((package, source_path, loaded, loading)) = saved {
            self.package = package;
            self.source_path = source_path;
            self.loaded = loaded;
            self.loading = loading;
        }
        r
    }

    fn run_file_inner(
        &mut self,
        env: &mut JNIEnv,
        src: &str,
        path: Option<PathBuf>,
        root: Option<PathBuf>,
    ) -> Result<(), String> {
        // lambda / 方法引用 / 脚本对象三个注册表都是会话级生命周期，
        // 不能按 eval 清：脚本在第 1 次 eval 里注册到宿主的回调（监听器、
        // 代理、方法引用），热更新再 eval 之后必须仍然可用。
        // 按 eval 清还会让按下标编址的 method_refs 负 id 错位命中新条目。
        // 内存回收挂在会话销毁上（Session 整体 drop + clear_session_registries）。
        // 上一次 eval 的表达式结果不能残留到本次
        self.last_value = Value::Null;
        self.class_exists.clear();
        self.package = None;
        self.source_path = path.clone();
        if root.is_some() {
            self.script_root = root;
        }
        self.loaded.clear();
        self.loading.clear();
        if let Some(p) = &path {
            self.loaded.insert(p.to_string_lossy().into_owned());
        }
        let __t0 = std::time::Instant::now();
        let (stmts, top_lines, block_lines) = parser::parse_with_lines(src)?;
        self.block_lines = block_lines;
        let __t_parse = __t0.elapsed();
        self.package = scan_package(&stmts)?;
        // 解析完成后先做泛型类型检查，发现错误则不执行脚本
        crate::typecheck::check(env, &stmts, &top_lines, &self.block_lines)
            .map_err(format_eval_error)?;
        let __t_check = __t0.elapsed();
        for s in &stmts {
            match s {
                Stmt::Func(f) => {
                    self.define_func(f);
                }
                Stmt::Class(def) => {
                    self.insert_class_tree(def, None);
                }
                _ => {}
            }
        }
        let __t_defs = __t0.elapsed();
        // 直接在顶层作用域执行：多次 eval 之间变量与函数都保留。
        // 顶层 `this` 指向脚本自身对象（与 BeanShell 的 bsh.This 一致）。
        self.this_stack.push(Value::ScriptObj(self.script_this.clone()));
        // 此刻已存在的作用域属于脚本顶层；函数帧回查外层变量时最多到这里。
        self.global_floor = self.scopes.len();
        let r = self.exec_top_list(env, &stmts, &top_lines);
        let __t_exec = __t0.elapsed();
        // 默认不写：每次 eval 一条 error 级日志会刷屏，也干扰按 error 过滤的排查。
        if java::timing_log_enabled(env) {
            crate::log_error(
                env,
                &format!(
                    "[timing] bytes={} parse={:.1}ms check={:.1}ms defs={:.1}ms exec={:.1}ms",
                    src.len(),
                    __t_parse.as_secs_f64() * 1000.0,
                    (__t_check - __t_parse).as_secs_f64() * 1000.0,
                    (__t_defs - __t_check).as_secs_f64() * 1000.0,
                    (__t_exec - __t_defs).as_secs_f64() * 1000.0,
                ),
            );
        }
        self.this_stack.pop();
        // 无论成败都把缓冲里的输出送出去，否则报错前打印的内容会丢。
        self.flush_out(env);
        // `yield` 只能在 switch 表达式里供值。写在 switch 语句里已由 `exec_switch` 拦下；
        // 顶层直接写 `yield x;` 时 Flow 会一路传到这里，以前被静默丢弃，
        // 脚本看起来「正常结束」，值也没了。
        match r.map_err(format_eval_error)? {
            Flow::Yield(_) => Err("yield outside of a switch expression".to_string()),
            // 顶层 `return` / `break` / `continue` 保持 BeanShell 的脚本语义：
            // `return` 提前结束脚本，其余由对应语句自身处理。
            _ => Ok(()),
        }
    }

    /// 只收集文件里的定义（`package`/`import`/`func`/`class`），不执行顶层语句。
    ///
    /// 供 `ensure_class` 按需加载依赖文件使用：Java 类文件里本来也不允许
    /// 出现可执行的顶层语句，所以只取定义既安全又符合直觉。
    fn declare_file(&mut self, env: &mut JNIEnv, path: &Path) -> Result<(), String> {
        let key = path.to_string_lossy().into_owned();
        if self.loaded.contains(&key) || self.loading.contains(&key) {
            return Ok(());
        }
        let src = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot load {}: {e}", path.display()))?;
        let stmts = parser::parse(&src)?;
        self.loading.insert(key.clone());
        let saved_pkg = self.package.take();
        let saved_path = self.source_path.replace(path.to_path_buf());
        let r = self.collect_defs(env, &stmts);
        self.package = saved_pkg;
        self.source_path = saved_path;
        self.loading.remove(&key);
        if r.is_ok() {
            // 失败不能记进 loaded：否则后续引用直接返回 Ok，真实错误（解析/类型检查）
            // 会被「类不存在」掩盖，也没机会重试。
            self.loaded.insert(key);
        }
        r
    }

    fn collect_defs(&mut self, env: &mut JNIEnv, stmts: &[Stmt]) -> Result<(), String> {
        self.package = scan_package(stmts)?;
        for s in stmts {
            if let Stmt::Import { name, is_static } = s {
                self.do_import(name, *is_static);
            }
        }
        for s in stmts {
            match s {
                Stmt::Func(f) => self.define_func(f),
                Stmt::Class(def) => {
                    let keys = self.insert_class_tree(def, None);
                    self.rewrite_supertypes(env, &keys)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// 解析脚本类名；未命中时按包/目录规则从磁盘加载同名 `.java` 文件。
    ///
    /// 返回 `Ok(None)` 表示「不是脚本类」，调用方继续按 Java 类解析；
    /// 依赖文件读取/解析/类型检查失败则返回 `Err`，把原始错误透给用户。
    fn ensure_class(&mut self, env: &mut JNIEnv, name: &str) -> Result<Option<String>, String> {
        if let Some(k) = self.script_class_name(name) {
            return Ok(Some(k));
        }
        // 只有声明了 package 的脚本才启用按目录加载，避免影响旧脚本。
        let (pkg, root) = match (self.package.clone(), self.script_root.clone()) {
            (Some(p), Some(r)) => (p, r),
            _ => return Ok(None),
        };
        let mut cands: Vec<PathBuf> = Vec::new();
        // 先看当前文件所在目录，再按包路径展开（两者在标准布局下是同一个目录）。
        if let Some(dir) = self.source_path.as_ref().and_then(|p| p.parent()) {
            let name = name.rsplit('.').next().unwrap_or(name);
            cands.push(dir.join(format!("{name}.java")));
        }
        // `import a.b.Foo;` 之后写 `Foo`：按导入的完整名定位。
        let imported = self
            .imports
            .get(name)
            .cloned()
            .filter(|s| !s.ends_with(".*"));
        if let Some(full) = &imported {
            cands.push(package_path(&root, full));
        }
        // `import a.b.*;` 之后写 `Foo`：按通配符包逐个尝试磁盘文件。
        if !name.contains('.') {
            for w in self.wildcards.clone() {
                cands.push(package_path(&root, &format!("{w}.{name}")));
            }
        }
        if name.contains('.') {
            cands.push(package_path(&root, name));
            let rel = format!("{pkg}.{name}");
            cands.push(package_path(&root, &rel));
        } else {
            let rel = format!("{pkg}.{name}");
            cands.push(package_path(&root, &rel));
        }
        for p in cands {
            if p.is_file() {
                self.declare_file(env, &p)
                    .map_err(|e| format!("{}: {e}", p.display()))?;
                return Ok(self.script_class_name(name));
            }
        }
        Ok(None)
    }

    /// 最近一次顶层表达式语句的值；宿主在 eval 结束后读它（对应 onResult 回调）。
    pub fn last_value(&self) -> &Value {
        &self.last_value
    }

    fn enter(&mut self) -> Result<(), String> {
        if self.is_closed() {
            return Err("interpreter session closed".to_string());
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Err("java.lang.StackOverflowError: call depth exceeded".to_string());
        }
        Ok(())
    }

    fn leave(&mut self) {
        if self.depth > 0 {
            self.depth -= 1;
        }
    }

    // ------------------------------------------------------------ 类表

    /// 把脚本中的类名归一化为类表键（嵌套类为 `Outer$Inner`）。
    ///
    /// 依次尝试：精确名、点号转 `$`、导入的脚本类、当前包下、
    /// 当前类上下文中的嵌套类、唯一位于末段的名字。
    fn script_class_name(&self, name: &str) -> Option<String> {
        if self.classes.contains_key(name) {
            return Some(name.to_string());
        }
        // 没有点号时不分配 `dotted`；类表为空时后面的候选和全表扫描都不可能命中。
        let dotted_owned;
        let dotted: &str = if name.contains('.') {
            dotted_owned = name.replace('.', "$");
            &dotted_owned
        } else {
            name
        };
        if self.classes.is_empty() {
            return None;
        }
        if self.classes.contains_key(dotted) {
            return Some(dotted.to_string());
        }
        // `import a.b.Foo;` 之后写 `Foo`（相对导入会先被 do_import 补成完整名）。
        if let Some(full) = self.imports.get(name) {
            if self.classes.contains_key(full) {
                return Some(full.clone());
            }
            let d = full.replace('.', "$");
            if self.classes.contains_key(&d) {
                return Some(d);
            }
        }
        // `import a.b.*;` 之后写 `Foo`：按通配符包前缀查找，
        // 与类型检查里的 is_known_class 保持一致（否则编译期认识、运行期找不到）。
        if !name.contains('.') {
            for w in &self.wildcards {
                let cand = format!("{w}.{name}");
                if self.classes.contains_key(&cand) {
                    return Some(cand);
                }
                if std::ptr::eq(dotted, name) {
                    continue;
                }
                let cand = format!("{w}.{dotted}");
                if self.classes.contains_key(&cand) {
                    return Some(cand);
                }
            }
        }
        // 同包：`package a.b;` 里的类注册在 `a.b.Foo`。
        if let Some(pkg) = &self.package {
            let cand = format!("{pkg}.{name}");
            if self.classes.contains_key(&cand) {
                return Some(cand);
            }
            let cand = format!("{pkg}.{dotted}");
            if self.classes.contains_key(&cand) {
                return Some(cand);
            }
        }
        let simple = name.rsplit('.').next().unwrap_or(name);
        for enclosing in self.class_stack.iter().rev() {
            let cand = format!("{enclosing}${simple}");
            if self.classes.contains_key(&cand) {
                return Some(cand);
            }
        }
        let suffix = format!("${simple}");
        let dot_suffix = format!(".{simple}");
        let mut hit: Option<&String> = None;
        for k in self.classes.keys() {
            if k.ends_with(&suffix) || k.ends_with(&dot_suffix) {
                if hit.is_some() {
                    return None;
                }
                hit = Some(k);
            }
        }
        hit.cloned()
    }

    /// 递归注册类及其嵌套类型，返回本次涉及的类表键。
    fn insert_class_tree(&mut self, def: &ClassDef, outer: Option<&str>) -> Vec<String> {
        let key = match outer {
            Some(o) => format!("{o}${}", def.name),
            // 有 package 时顶层类用完整名登记，同包/跨包解析依赖这一点。
            None => match &self.package {
                Some(p) => format!("{p}.{}", def.name),
                None => def.name.clone(),
            },
        };
        if let Some(info) = self.classes.get_mut(&key) {
            info.def = def.clone();
        } else {
            self.classes.insert(
                key.clone(),
                ClassInfo {
                    def: def.clone(),
                    statics: HashMap::new(),
                    inited: false,
                },
            );
        }
        // 类定义被深拷贝进类表，静态块 / 实例块的语句列表地址变了；
        // 把行号表对应到新地址，块里出错时才能报出语句行号。
        let stored = &self.classes[&key].def;
        let mut moved: Vec<(usize, usize)> = vec![(
            def.static_init.as_ptr() as usize,
            stored.static_init.as_ptr() as usize,
        )];
        for (from, to) in def.instance_init.iter().zip(&stored.instance_init) {
            moved.push((from.body.as_ptr() as usize, to.body.as_ptr() as usize));
        }
        let entries: Vec<(usize, Vec<usize>)> = moved
            .into_iter()
            .filter_map(|(from, to)| {
                self.block_lines.get(&from).map(|l| (to, l.clone()))
            })
            .collect();
        self.block_lines.extend(entries);
        // 嵌套类型只用限定名登记，简单名通过 script_class_name 归一化查找，
        // 避免同一类型出现两份 statics。
        let mut keys = vec![key.clone()];
        for n in &def.nested {
            keys.extend(self.insert_class_tree(n, Some(&key)));
        }
        keys
    }

    /// 把父类/接口名改写为归一化后的类表键。
    ///
    /// 父类型可能定义在别的 `.java` 文件里，这里顺带按包规则加载。
    fn rewrite_supertypes(&mut self, env: &mut JNIEnv, keys: &[String]) -> Result<(), String> {
        for key in keys {
            let (kind, sup, ifaces) = match self.classes.get(key) {
                Some(i) => (i.def.kind, i.def.super_name.clone(), i.def.interfaces.clone()),
                None => continue,
            };
            let new_sup = match sup.clone() {
                Some(s) => self.ensure_class(env, &s)?,
                None => None,
            };
            // 脚本类继承 Java 类现在会生成真实子类（与匿名写法同一套子类桥，
            // 见 `new_java_subclass`），所以不再一律拒绝。
            // 但「脚本构造器 + 宿主构造器串联」还没做：声明了构造器就先拒绝，
            // 免得静默生成了一个没跑过脚本构造器的对象。
            if kind == ClassKind::Class {
                if let Some(name) = new_sup.as_deref().or(sup.as_deref()) {
                    let simple = name.rsplit('.').next().unwrap_or(name);
                    if simple != "Object"
                        && self.script_class_name(name).is_none()
                        && self.is_class(env, name)
                        && self
                            .classes
                            .get(key)
                            .map(|i| !i.def.ctors.is_empty())
                            .unwrap_or(false)
                    {
                        return Err(format!(
                            "脚本类 {key} 继承了 Java 类 {name} 并声明了自己的构造器；\
                             请改用匿名写法 `new {name}(...) {{ ... }}`"
                        ));
                    }
                }
            }
            let mut new_ifaces: Vec<String> = Vec::with_capacity(ifaces.len());
            for i in ifaces.iter() {
                match self.ensure_class(env, i)? {
                    Some(k) => new_ifaces.push(k),
                    None => new_ifaces.push(i.clone()),
                }
            }
            if let Some(info) = self.classes.get_mut(key) {
                if new_sup.is_some() {
                    info.def.super_name = new_sup;
                }
                info.def.interfaces = new_ifaces;
            }
        }
        Ok(())
    }

    fn class_chain(&self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let mut cur = Some(name.to_string());
        while let Some(c) = cur {
            if seen.iter().any(|x| x == &c) {
                break;
            }
            seen.push(c.clone());
            out.push(c.clone());
            cur = self
                .classes
                .get(&c)
                .and_then(|i| i.def.super_name.clone())
                // 父类名可能是未归一化的写法（例如定义在别的文件里还没加载），
                // 每走一步都尝试归一化，避免链条提前断掉。
                .map(|s| self.script_class_name(&s).unwrap_or(s));
        }
        out.reverse();
        out
    }

    fn get_static(&self, class: &str, name: &str) -> Option<Value> {
        let chain = self.class_chain(class);
        for c in chain.iter().rev() {
            if let Some(info) = self.classes.get(c) {
                if let Some(v) = info.statics.get(name) {
                    return Some(v.clone());
                }
            }
        }
        None
    }

    fn set_static(&mut self, class: &str, name: &str, v: Value) -> bool {
        let ty = self.static_field_type(class, name);
        let v = match ty {
            Some(t) => coerce_decl(&t, v),
            None => v,
        };
        let chain = self.class_chain(class);
        for c in chain.iter().rev() {
            if let Some(info) = self.classes.get_mut(c) {
                if info.statics.contains_key(name) {
                    info.statics.insert(name.to_string(), v);
                    return true;
                }
            }
        }
        false
    }

    /// 静态字段的声明类型（沿继承链查找）。
    fn static_field_type(&self, class: &str, name: &str) -> Option<TypeRef> {
        for c in self.class_chain(class).iter().rev() {
            if let Some(info) = self.classes.get(c) {
                if let Some(f) = info
                    .def
                    .fields
                    .iter()
                    .find(|f| f.is_static && f.name == name)
                {
                    return Some(f.ty.clone());
                }
            }
        }
        None
    }

    /// 实例字段的声明类型（沿继承链查找）。
    fn instance_field_type(&self, class: &str, name: &str) -> Option<TypeRef> {
        for c in self.class_chain(class).iter().rev() {
            if let Some(info) = self.classes.get(c) {
                if let Some(f) = info
                    .def
                    .fields
                    .iter()
                    .find(|f| !f.is_static && f.name == name)
                {
                    return Some(f.ty.clone());
                }
            }
        }
        None
    }

    fn put_static(&mut self, class: &str, name: &str, v: Value) {
        if let Some(info) = self.classes.get_mut(class) {
            info.statics.insert(name.to_string(), v);
        }
    }

    /// 收集继承链上所有同名实例方法。派生类在前，具体实现与抽象声明分开返回，
    /// 以便调用方先按重载择优、再回退到抽象声明（抛出 AbstractMethodError）。
    fn collect_instance_methods(
        &self,
        class: &str,
        name: &str,
        visited: &mut Vec<String>,
        concrete: &mut Vec<(String, Rc<MethodDef>)>,
        abstracts: &mut Vec<(String, Rc<MethodDef>)>,
    ) {
        if visited.iter().any(|c| c == class) {
            return;
        }
        visited.push(class.to_string());
        let info = match self.classes.get(class) {
            Some(i) => i,
            None => return,
        };
        for m in &info.def.methods {
            if m.is_static || m.name != name {
                continue;
            }
            if m.is_abstract {
                abstracts.push((class.to_string(), m.clone()));
            } else {
                concrete.push((class.to_string(), m.clone()));
            }
        }
        if let Some(sup) = &info.def.super_name {
            self.collect_instance_methods(sup, name, visited, concrete, abstracts);
        }
        for i in &info.def.interfaces {
            self.collect_instance_methods(i, name, visited, concrete, abstracts);
        }
    }

    fn collect_static_methods(
        &self,
        class: &str,
        name: &str,
        visited: &mut Vec<String>,
        out: &mut Vec<(String, Rc<MethodDef>)>,
    ) {
        if visited.iter().any(|c| c == class) {
            return;
        }
        visited.push(class.to_string());
        let info = match self.classes.get(class) {
            Some(i) => i,
            None => return,
        };
        for m in &info.def.methods {
            if m.is_static && m.name == name {
                out.push((class.to_string(), m.clone()));
            }
        }
        if let Some(sup) = &info.def.super_name {
            self.collect_static_methods(sup, name, visited, out);
        }
        for i in &info.def.interfaces {
            self.collect_static_methods(i, name, visited, out);
        }
    }

    /// 按实参类型选中最匹配的实例方法。
    fn find_method_owner(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        name: &str,
        args: &[Value],
    ) -> Option<(String, Rc<MethodDef>)> {
        let mut visited = Vec::new();
        let mut concrete = Vec::new();
        let mut abstracts = Vec::new();
        self.collect_instance_methods(class, name, &mut visited, &mut concrete, &mut abstracts);
        if let Some(hit) = self.pick_overload(env, &concrete, args) {
            return Some(hit);
        }
        self.pick_overload(env, &abstracts, args)
    }

    fn has_instance_method(&self, class: &str, name: &str) -> bool {
        let mut visited = Vec::new();
        let mut concrete = Vec::new();
        let mut abstracts = Vec::new();
        self.collect_instance_methods(class, name, &mut visited, &mut concrete, &mut abstracts);
        !concrete.is_empty() || !abstracts.is_empty()
    }

    fn find_static_method(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        name: &str,
        args: &[Value],
    ) -> Option<(String, Rc<MethodDef>)> {
        let mut visited = Vec::new();
        let mut cands = Vec::new();
        self.collect_static_methods(class, name, &mut visited, &mut cands);
        self.pick_overload(env, &cands, args)
    }

    fn has_static_method(&self, class: &str, name: &str) -> bool {
        let mut visited = Vec::new();
        let mut cands = Vec::new();
        self.collect_static_methods(class, name, &mut visited, &mut cands);
        !cands.is_empty()
    }

    /// 方法形参类型名（供 `Method.getParameterTypes`）。
    fn method_param_types(&mut self, env: &mut JNIEnv, owner: &str, name: &str) -> Vec<String> {
        let script = self.classes.get(owner).and_then(|info| {
            info.def
                .methods
                .iter()
                .find(|m| m.name == name)
                .map(|m| m.params.iter().map(|p| type_ref_name(&p.ty)).collect())
        });
        if let Some(v) = script {
            return v;
        }
        let full = self.resolve_class_name(env, owner);
        java::method_meta(env, &full, name)
            .map(|m| m.into_iter().skip(2).collect())
            .unwrap_or_default()
    }

    /// 方法返回类型名（构造器或无返回时为 None）。
    fn method_return_type(&mut self, env: &mut JNIEnv, owner: &str, name: &str) -> Option<String> {
        let script = self.classes.get(owner).and_then(|info| {
            info.def
                .methods
                .iter()
                .find(|m| m.name == name)
                .and_then(|m| m.ret.as_ref().map(type_ref_name))
        });
        if script.is_some() {
            return script;
        }
        let full = self.resolve_class_name(env, owner);
        java::method_meta(env, &full, name).and_then(|m| m.get(1).cloned())
    }

    /// 方法修饰符位（脚本方法按 public + static/abstract 推导）。
    fn method_modifiers(&mut self, env: &mut JNIEnv, owner: &str, name: &str) -> i32 {
        let script = self.classes.get(owner).and_then(|info| {
            info.def.methods.iter().find(|m| m.name == name).map(|m| {
                let mut mods = 0x1; // PUBLIC
                if m.is_static {
                    mods |= 0x8;
                }
                if m.is_abstract {
                    mods |= 0x400;
                }
                mods
            })
        });
        if let Some(v) = script {
            return v;
        }
        let full = self.resolve_class_name(env, owner);
        java::method_meta(env, &full, name)
            .and_then(|m| m.first().and_then(|s| s.parse().ok()))
            .unwrap_or(1)
    }

    fn method_is_varargs(&self, owner: &str, name: &str) -> bool {
        self.classes
            .get(owner)
            .and_then(|info| info.def.methods.iter().find(|m| m.name == name))
            .map(|m| m.varargs)
            .unwrap_or(false)
    }

    fn find_ctor(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        args: &[Value],
    ) -> Option<(String, Rc<MethodDef>)> {
        let chain = self.class_chain(class);
        for c in chain.iter().rev() {
            if let Some(info) = self.classes.get(c) {
                let cands: Vec<(String, Rc<MethodDef>)> = info
                    .def
                    .ctors
                    .iter()
                    .map(|m| (c.clone(), m.clone()))
                    .collect();
                if let Some(hit) = self.pick_overload(env, &cands, args) {
                    return Some(hit);
                }
            }
        }
        None
    }

    /// 候选只有一个时直接返回；多个时按形参与实参的匹配度打分取最高。
    fn pick_overload(
        &mut self,
        env: &mut JNIEnv,
        cands: &[(String, Rc<MethodDef>)],
        args: &[Value],
    ) -> Option<(String, Rc<MethodDef>)> {
        if cands.is_empty() {
            return None;
        }
        if cands.len() == 1 {
            let (o, m) = &cands[0];
            if arity_ok(m.params.len(), m.varargs, args.len()) {
                return Some((o.clone(), m.clone()));
            }
            return None;
        }
        let mut best: Option<(i32, &(String, Rc<MethodDef>))> = None;
        let mut arity_fallback: Option<&(String, Rc<MethodDef>)> = None;
        for cand in cands {
            if arity_fallback.is_none() && arity_ok(cand.1.params.len(), cand.1.varargs, args.len()) {
                arity_fallback = Some(cand);
            }
            if let Some(s) = self.score_call(env, &cand.1.params, cand.1.varargs, args) {
                if best.as_ref().map_or(true, |(b, _)| s > *b) {
                    best = Some((s, cand));
                }
            }
        }
        if let Some((_, c)) = best {
            return Some((c.0.clone(), c.1.clone()));
        }
        arity_fallback.map(|c| (c.0.clone(), c.1.clone()))
    }

    /// 重载打分：返回 None 表示该候选的参数列表不适用于当前实参。
    fn score_call(
        &mut self,
        env: &mut JNIEnv,
        params: &[Param],
        varargs: bool,
        args: &[Value],
    ) -> Option<i32> {
        if !varargs {
            if params.len() != args.len() {
                return None;
            }
            let mut total = 0;
            for (p, a) in params.iter().zip(args.iter()) {
                total += self.score_param(env, &p.ty, a)?;
            }
            return Some(total);
        }
        let fixed = params.len().checked_sub(1)?;
        if args.len() < fixed {
            return None;
        }
        let mut total = 0;
        for i in 0..fixed {
            total += self.score_param(env, &params[i].ty, &args[i])?;
        }
        let arr_ty = &params[fixed].ty;
        // 末位实参本身就是数组时按整体传入，优先于逐个展开。
        if args.len() == params.len() {
            if let Some(s) = self.score_param(env, arr_ty, &args[fixed]) {
                return Some(total + s + 2);
            }
        }
        let elem_ty = TypeRef {
            raw: arr_ty.raw.clone(),
            args: arr_ty.args.clone(),
            dims: arr_ty.dims.saturating_sub(1),
        };
        for a in &args[fixed..] {
            total += self.score_param(env, &elem_ty, a)?;
        }
        Some(total)
    }

    /// 单个形参与实参的匹配度：越具体分数越高，0 以下视为不可用（用 None 表示）。
    fn score_param(&mut self, env: &mut JNIEnv, ty: &TypeRef, v: &Value) -> Option<i32> {
        if ty.dims > 0 {
            return match v {
                Value::Null => Some(1),
                Value::Array(_) => Some(8),
                Value::Obj(_) => {
                    if java::is_instance(env, v, &ty.raw) {
                        Some(6)
                    } else {
                        None
                    }
                }
                _ => None,
            };
        }
        let simple = raw_simple(&ty.raw);
        match v {
            Value::Null => {
                if is_primitive_type(simple) {
                    None
                } else {
                    Some(1)
                }
            }
            Value::Bool(_) => match simple {
                "boolean" | "Boolean" => Some(8),
                "Object" => Some(1),
                _ => None,
            },
            Value::Byte(_) | Value::Short(_) => match simple {
                "byte" | "short" | "Byte" | "Short" => Some(9),
                "int" | "Integer" => Some(7),
                "long" | "Long" => Some(6),
                "float" | "Float" | "double" | "Double" | "Number" => Some(4),
                "Comparable" | "Serializable" => Some(2),
                "Object" => Some(1),
                _ => None,
            },
            Value::Int(_) => match simple {
                "int" | "Integer" => Some(8),
                "long" | "Long" => Some(7),
                "short" | "Short" | "byte" | "Byte" => Some(6),
                "float" | "Float" | "double" | "Double" | "Number" => Some(4),
                "Comparable" | "Serializable" => Some(2),
                "Object" => Some(1),
                _ => None,
            },
            Value::Long(_) => match simple {
                "long" | "Long" => Some(8),
                "float" | "Float" | "double" | "Double" | "Number" => Some(4),
                "Comparable" | "Serializable" => Some(2),
                "Object" => Some(1),
                _ => None,
            },
            Value::Float(_) => match simple {
                "double" | "Double" => Some(8),
                "float" | "Float" => Some(7),
                "Number" => Some(3),
                "Object" => Some(1),
                _ => None,
            },
            Value::Float32(_) => match simple {
                "float" | "Float" => Some(8),
                "double" | "Double" => Some(7),
                "Number" => Some(3),
                "Object" => Some(1),
                _ => None,
            },
            Value::Char(_) => match simple {
                "char" | "Character" => Some(8),
                "int" | "Integer" => Some(6),
                "long" | "Long" | "Object" => Some(2),
                _ => None,
            },
            Value::Str(_) => match simple {
                "String" => Some(8),
                "CharSequence" => Some(6),
                "Comparable" => Some(5),
                "Serializable" => Some(4),
                "Object" => Some(1),
                _ => None,
            },
            Value::Array(_) => match simple {
                "Object" => Some(1),
                _ => None,
            },
            Value::ScriptObj(rc) => {
                let cls = rc.borrow().class.clone();
                if raw_simple(&cls) == simple {
                    Some(8)
                } else if self.script_is_a(&cls, &ty.raw) {
                    Some(6)
                } else if simple == "Object" {
                    Some(1)
                } else {
                    None
                }
            }
            Value::ClassRef(_) => match simple {
                "Class" => Some(8),
                "Object" => Some(1),
                _ => None,
            },
            // 脚本 lambda 与 Java 函数式接口的适配交给 Java 侧，这里只做兜底排序。
            // lambda / 方法引用：只有声明成 Object，或目标确实是「参数个数对得上的函数式接口」
            // 才参与重载。对不上的直接淘汰，避免 `foo(Function)` / `foo(BiFunction)` 选错行。
            // 类名解析不出来的（脚本类、未导入的简单名）维持原来的兜底分。
            Value::Lambda(c) => {
                if matches!(simple, "Object" | "Serializable") {
                    return Some(1);
                }
                // 脚本层 interface：按 SAM 参数个数匹配，能在重载里优先选中。
                if let Some(key) = self.script_class_name(&ty.raw) {
                    if self.classes.get(&key).map(|i| i.def.kind) == Some(ClassKind::Interface) {
                        return self
                            .script_iface_sam(&key, Some(c.params.len()))
                            .map(|_| 6);
                    }
                }
                let full = self.resolve_class_name(env, &ty.raw);
                if !self.is_class(env, &full) {
                    Some(2)
                } else {
                    let arity = java::functional_arity(env, &full);
                    (arity >= 0 && arity as usize == c.params.len()).then_some(6)
                }
            }
            Value::MethodRef(_, _) => {
                if matches!(simple, "Object" | "Serializable") {
                    return Some(1);
                }
                if let Some(key) = self.script_class_name(&ty.raw) {
                    if self.classes.get(&key).map(|i| i.def.kind) == Some(ClassKind::Interface) {
                        return self.script_iface_sam(&key, None).map(|_| 6);
                    }
                }
                let full = self.resolve_class_name(env, &ty.raw);
                if !self.is_class(env, &full) {
                    Some(2)
                } else {
                    (java::functional_arity(env, &full) >= 0).then_some(6)
                }
            }
            Value::Obj(_) => {
                if simple == "Object" {
                    Some(1)
                } else if java::is_instance(env, v, &ty.raw) {
                    Some(8)
                } else {
                    None
                }
            }
        }
    }

    /// 顶层函数重载：按形参签名登记，同签名覆盖，异签名并存。
    fn define_func(&mut self, f: &Rc<FuncDef>) {
        // 函数定义按 Rc 共享（不深拷贝）：体内语句列表的地址不变，
        // 行号表和嵌套块的地址关联在函数表里依然有效。
        let r = Rc::clone(f);
        // 候选表以 Rc 共享；只有这里会改，改时若已被调用方克隆则整体复制一次。
        let list = self.funcs.entry(f.name.clone()).or_default();
        let list = Rc::make_mut(list);
        if let Some(slot) = list.iter_mut().find(|x| same_signature(x, f)) {
            *slot = r;
        } else {
            list.push(r);
        }
    }

    fn find_func(&mut self, env: &mut JNIEnv, name: &str, args: &[Value]) -> Option<Rc<FuncDef>> {
        // 多个重载时也只克隆一个 Rc，不复制整张候选表。
        let list = Rc::clone(self.funcs.get(name)?);
        if list.len() <= 1 {
            return Some(Rc::clone(&list[0]));
        }
        let mut best: Option<(i32, &Rc<FuncDef>)> = None;
        let mut arity_fallback: Option<&Rc<FuncDef>> = None;
        for f in list.iter() {
            if arity_fallback.is_none() && arity_ok(f.params.len(), f.varargs, args.len()) {
                arity_fallback = Some(f);
            }
            if let Some(s) = self.score_call(env, &f.params, f.varargs, args) {
                if best.as_ref().map_or(true, |(b, _)| s > *b) {
                    best = Some((s, f));
                }
            }
        }
        best.map(|(_, f)| f.clone())
            .or_else(|| arity_fallback.cloned())
    }

    fn script_is_a(&self, class: &str, target: &str) -> bool {
        let target_simple = target.rsplit('.').next().unwrap_or(target);
        let mut stack = vec![class.to_string()];
        let mut seen: Vec<String> = Vec::new();
        while let Some(c) = stack.pop() {
            if seen.iter().any(|x| x == &c) {
                continue;
            }
            seen.push(c.clone());
            let cs = c.rsplit('.').next().unwrap_or(c.as_str());
            if c == target || cs == target_simple {
                return true;
            }
            if let Some(info) = self.classes.get(&c) {
                if let Some(s) = &info.def.super_name {
                    stack.push(s.clone());
                }
                for i in &info.def.interfaces {
                    stack.push(i.clone());
                }
            }
        }
        false
    }

    /// 沿继承链判断是否枚举（枚举常量的匿名类体是枚举的子类）。
    fn is_enum_class(&self, class: &str) -> bool {
        let mut seen: Vec<String> = Vec::new();
        let mut cur = Some(class.to_string());
        while let Some(c) = cur {
            if seen.iter().any(|x| x == &c) {
                break;
            }
            seen.push(c.clone());
            match self.classes.get(&c) {
                Some(i) => {
                    if i.def.kind == ClassKind::Enum {
                        return true;
                    }
                    cur = i.def.super_name.clone();
                }
                None => break,
            }
        }
        false
    }

    // ------------------------------------------------------------ 类定义

    fn define_class(&mut self, env: &mut JNIEnv, def: &ClassDef) -> Result<(), String> {
        let keys = self.insert_class_tree(def, None);
        // 先统一改写父类型，保证静态初始化时的继承链已经是归一化键。
        self.rewrite_supertypes(env, &keys)?;
        for key in &keys {
            let inited = self.classes.get(key).map(|i| i.inited).unwrap_or(true);
            if !inited {
                self.init_statics(env, key)?;
            }
        }
        Ok(())
    }

    /// 首次使用某个脚本类时执行静态初始化（与 Java 的类初始化时机一致）。
    ///
    /// 主动写在文件里的类在 `define_class` 时已经初始化过；
    /// 按需从磁盘加载进来的类要等到第一次用到时才补跑。
    fn ensure_inited(&mut self, env: &mut JNIEnv, key: &str) -> Result<(), String> {
        match self.classes.get(key) {
            Some(i) if i.inited => Ok(()),
            Some(_) => self.init_statics(env, key),
            None => Ok(()),
        }
    }

    fn init_statics(&mut self, env: &mut JNIEnv, class: &str) -> Result<(), String> {
        let def = match self.classes.get(class) {
            Some(i) => i.def.clone(),
            None => return Ok(()),
        };
        // 这里又拷贝了一份类定义，静态块的行号表要对应到新地址。
        let from = self.classes[class].def.static_init.as_ptr() as usize;
        let to = def.static_init.as_ptr() as usize;
        if let Some(lines) = self.block_lines.get(&from).cloned() {
            self.block_lines.insert(to, lines);
        }
        // 进入 body 之前就标记「正在初始化」：静态初始化里 `new` 本类会重入到这里，
        // 此时直接返回（字段只有类型默认值，正是 Java 的部分初始化状态）；
        // 若等 body 成功后才置位，重入会看到 inited = false 而无限递归。
        match self.classes.get_mut(class) {
            Some(info) => {
                if info.inited {
                    return Ok(());
                }
                info.inited = true;
            }
            None => return Ok(()),
        }
        self.class_stack.push(class.to_string());
        let r = self.init_statics_body(env, class, &def);
        self.class_stack.pop();
        if r.is_err() {
            // 初始化失败回滚，下次用到时重新尝试
            if let Some(info) = self.classes.get_mut(class) {
                info.inited = false;
            }
        }
        r
    }

    fn init_statics_body(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        def: &ClassDef,
    ) -> Result<(), String> {
        // 1) 静态字段先占位（按类型隐式初始化，与实例字段同一套规则）
        for f in &def.fields {
            if f.is_static {
                self.put_static(class, &f.name, field_default(&f.ty));
            }
        }
        // 2) 枚举常量
        for (i, ec) in def.enum_consts.iter().enumerate() {
            let mut vals = Vec::with_capacity(ec.args.len());
            for a in &ec.args {
                vals.push(self.eval(env, a)?);
            }
            // 带匿名类体的常量实例化其合成子类（`Color$1`），否则实例化枚举本身。
            let target = match &ec.body_class {
                Some(simple) => format!("{class}${simple}"),
                None => class.to_string(),
            };
            let obj = self.create_instance(env, &target, &vals)?;
            if let Value::ScriptObj(rc) = &obj {
                let rc = rc.clone();
                let mut inst = rc.borrow_mut();
                inst.fields
                    .insert("__name".to_string(), Value::Str(ec.name.clone().into()));
                inst.fields
                    .insert("__ordinal".to_string(), Value::Int(i as i64));
            }
            self.put_static(class, &ec.name, obj);
        }
        // 3) 静态字段初始化
        for f in &def.fields {
            if f.is_static {
                if let Some(e) = &f.init {
                    let v = coerce_decl(&f.ty, self.eval(env, e)?);
                    self.put_static(class, &f.name, v);
                }
            }
        }
        // 4) static { ... }
        if !def.static_init.is_empty() {
            match self
                .exec_list(env, &def.static_init)
                .map_err(|e| format!("{e}\n    at {class}.<clinit>"))?
            {
                Flow::Normal => {}
                // Java 不允许在初始化块里 return/break/continue（JLS 14.16、14.17）。
                // 以前这里直接丢掉 Flow，`static { return; }` 会静默通过。
                _ => {
                    return Err(format!(
                        "return/break/continue not allowed in a static initializer\n    at {class}.<clinit>"
                    ))
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ 实例

    /// 命名脚本类显式 `extends` 的父类若是 Java 类，返回它的全名。
    ///
    /// 只认一层：父类本身是脚本类时返回 None（那条链由父类自己处理）。
    fn java_super_of(&mut self, env: &mut JNIEnv, key: &str) -> Option<String> {
        let sup = self.classes.get(key)?.def.super_name.clone()?;
        if self.script_class_name(&sup).is_some() {
            return None;
        }
        let full = self.resolve_class_name(env, &sup);
        if self.is_class(env, &full) {
            Some(full)
        } else {
            None
        }
    }

    fn create_instance(
        &mut self,
        env: &mut JNIEnv,
        name: &str,
        args: &[Value],
    ) -> Result<Value, String> {
        if let Some(key) = self.ensure_class(env, name)? {
            let kind = self.classes.get(&key).map(|i| i.def.kind);
            if kind == Some(ClassKind::Interface) {
                return Err(format!("Can't create instance of an interface: {key}"));
            }
            // 按需加载进来的类还没跑过静态初始化，首次 new 时补上。
            self.ensure_inited(env, &key)?;
            // 命名类显式 `extends` 一个 Java 类时，生成真实子类（和匿名写法同一套机制）：
            // 否则实例只是脚本对象，`java_handle` 为空，传不进宿主 API。
            if kind == Some(ClassKind::Class) {
                if let Some(super_full) = self.java_super_of(env, &key) {
                    let def = self
                        .classes
                        .get(&key)
                        .map(|i| i.def.clone())
                        .ok_or_else(|| format!("class {key} disappeared"))?;
                    if !def.ctors.is_empty() {
                        // 脚本构造器 + 宿主构造器串联（super(...)）还没做，
                        // 与其静默生成一个假对象，不如直接说清楚。
                        return Err(format!(
                            "{key} extends the Java class {super_full} and declares its own constructor; \
                             use the anonymous form `new {super_full}(...) {{ ... }}` instead"
                        ));
                    }
                    return self.new_java_subclass(env, &super_full, key.clone(), args.to_vec(), &def);
                }
            }
            let rc = Rc::new(RefCell::new(ScriptInstance {
                class: key.clone(),
                fields: HashMap::new(),
                java_handle: None,
            }));
            let chain = self.class_chain(&key);
            // 先只预置字段默认值：构造器里可能访问到尚未执行字段初始化的层
            // （父构造器回调子类方法），字段必须已经存在。
            for c in &chain {
                self.declare_instance_fields(c, &rc);
            }
            let this = Value::ScriptObj(rc.clone());
            self.call_ctor_chain(env, &key, &this, args)?;
            self.coerce_record_components(&key, &rc);
            return Ok(this);
        }
        let full = self.resolve_class_name(env, name);
        java::new_instance(env, &full, args)
    }

    /// 只给实例预置字段默认值（基本类型零值、引用/数组 `null`），不求值初始化表达式。
    ///
    /// 构造器执行前必须对整条继承链做完：父构造器可能回调子类方法，
    /// 此时那一层的字段初始化还没轮到，但字段本身必须已经存在。
    fn declare_instance_fields(&self, class: &str, inst: &Rc<RefCell<ScriptInstance>>) {
        let info = match self.classes.get(class) {
            Some(i) => i,
            None => return,
        };
        let mut b = inst.borrow_mut();
        for f in info.def.fields.iter().filter(|f| !f.is_static) {
            b.fields
                .entry(f.name.clone())
                .or_insert_with(|| field_default(&f.ty));
        }
    }

    /// 执行本层类的字段初始化表达式与实例块。
    ///
    /// JLS 的顺序是「super() 返回之后、本层构造器 body 之前」，
    /// 所以不能在 `create_instance` 里把整条继承链提前跑完：
    /// 子类字段初始化必须能读到父类构造器写入的值。
    fn run_instance_init(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        inst: &Rc<RefCell<ScriptInstance>>,
    ) -> Result<(), String> {
        let (fields, blocks): (Vec<FieldDef>, Vec<InitBlock>) = match self.classes.get(class) {
            Some(i) => (
                i.def
                    .fields
                    .iter()
                    .filter(|f| !f.is_static)
                    .cloned()
                    .collect(),
                i.def.instance_init.clone(),
            ),
            None => return Ok(()),
        };
        if fields.is_empty() && blocks.is_empty() {
            return Ok(());
        }
        self.class_stack.push(class.to_string());
        self.this_stack.push(Value::ScriptObj(inst.clone()));
        let r = self
            .init_instance_fields_body(env, &fields, &blocks, inst)
            .map_err(|e| format!("{e}\n    at {class}.<instance init>"));
        self.this_stack.pop();
        self.class_stack.pop();
        r
    }

    /// 对 `this` 所属的那一层执行字段初始化（`this` 一定是脚本实例）。
    fn init_own_fields(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        this: &Value,
    ) -> Result<(), String> {
        match this {
            Value::ScriptObj(rc) => self.run_instance_init(env, class, rc),
            _ => Ok(()),
        }
    }

    fn init_instance_fields_body(
        &mut self,
        env: &mut JNIEnv,
        fields: &[FieldDef],
        blocks: &[InitBlock],
        inst: &Rc<RefCell<ScriptInstance>>,
    ) -> Result<(), String> {
        let mut bi = 0usize;
        for (i, f) in fields.iter().enumerate() {
            // 实例块与字段初始化按源码文本顺序交错执行（JLS 8.6）。
            while bi < blocks.len() && blocks[bi].after_fields <= i {
                self.exec_init_block(env, &blocks[bi].body)?;
                bi += 1;
            }
            if let Some(e) = &f.init {
                let v = coerce_decl(&f.ty, self.eval(env, e)?);
                let mut b = inst.borrow_mut();
                b.fields.insert(f.name.clone(), v);
            }
        }
        while bi < blocks.len() {
            self.exec_init_block(env, &blocks[bi].body)?;
            bi += 1;
        }
        Ok(())
    }

    fn exec_init_block(&mut self, env: &mut JNIEnv, body: &[Stmt]) -> Result<(), String> {
        match self.exec_list(env, body)? {
            Flow::Normal => Ok(()),
            _ => Err("return/break/continue not allowed in an instance initializer".to_string()),
        }
    }

    fn call_ctor_chain(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        this: &Value,
        args: &[Value],
    ) -> Result<(), String> {
        if let Some((owner, m)) = self.find_ctor(env, class, args) {
            self.exec_ctor(env, &owner, this, &m, args)?;
            // 构造器本来不继承；这里沿用了「向上找构造器」的既有行为，
            // 于是被跳过的派生层相当于使用编译器合成的默认构造器，
            // 它们的字段初始化必须按父 → 子补上。
            self.init_skipped_fields(env, class, &owner, this)?;
            return Ok(());
        }
        if !args.is_empty() {
            return Err(format!("{class} has no matching constructor"));
        }
        self.invoke_default_ctor(env, class, this)
    }

    /// 构造器落到了祖先层时，把 `class` 到 `owner` 之间被跳过的派生层
    /// 按父 → 子补上字段初始化（相当于它们用了编译器合成的默认构造器）。
    fn init_skipped_fields(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        owner: &str,
        this: &Value,
    ) -> Result<(), String> {
        if owner == class {
            return Ok(());
        }
        let chain = self.class_chain(class);
        let skipped: Vec<String> = chain
            .iter()
            .skip_while(|c| c.as_str() != owner)
            .skip(1)
            .cloned()
            .collect();
        for c in &skipped {
            self.init_own_fields(env, c, this)?;
        }
        Ok(())
    }

    fn invoke_default_ctor(
        &mut self,
        env: &mut JNIEnv,
        class: &str,
        this: &Value,
    ) -> Result<(), String> {
        // 没有声明构造器的层由编译器合成默认构造器：`super(); <字段初始化>`。
        // 这些层的字段初始化同样要执行，不能因为跳过了它们的 body 就漏掉。
        let mut synthetic: Vec<String> = Vec::new();
        let mut found: Option<(String, Rc<MethodDef>)> = None;
        let mut cur = Some(class.to_string());
        let mut seen: Vec<String> = Vec::new();
        while let Some(c) = cur {
            if seen.iter().any(|x| x == &c) {
                break;
            }
            seen.push(c.clone());
            let def = match self.classes.get(&c) {
                Some(i) => i.def.clone(),
                None => break,
            };
            if let Some(m) = def.ctors.iter().find(|m| m.params.is_empty()) {
                found = Some((c, m.clone()));
                break;
            }
            synthetic.push(c);
            cur = def.super_name;
        }
        // 真实的无参构造器负责更上层的初始化，先执行它。
        if let Some((owner, m)) = found {
            self.exec_ctor(env, &owner, this, &m, &[])?;
        }
        // 再按父 → 子的顺序补上被跳过层的字段初始化。
        for c in synthetic.iter().rev() {
            self.init_own_fields(env, c, this)?;
        }
        Ok(())
    }

    fn exec_ctor(
        &mut self,
        env: &mut JNIEnv,
        owner: &str,
        this: &Value,
        m: &MethodDef,
        args: &[Value],
    ) -> Result<(), String> {
        self.enter()?;
        let mut scope = ScopeMap::default();
        bind_params(&mut scope, &m.params, m.varargs, args);
        self.scope_floors.push(self.scopes.len());
        self.scopes.push(Rc::new(RefCell::new(scope)));
        self.this_stack.push(this.clone());
        self.class_stack.push(owner.to_string());
        let r = self
            .exec_ctor_body(env, owner, this, &m.body)
            .map_err(|e| format!("{e}\n    at {owner}.<init>()"));
        self.class_stack.pop();
        self.this_stack.pop();
        self.pop_scope(env);
        self.scope_floors.pop();
        self.leave();
        match r? {
            Flow::Normal | Flow::Return(_) => Ok(()),
            _ => Err("break/continue not allowed in a constructor".to_string()),
        }
    }

    fn exec_ctor_body(
        &mut self,
        env: &mut JNIEnv,
        owner: &str,
        this: &Value,
        body: &[Stmt],
    ) -> Rt {
        if let Some(Stmt::Expr(Expr::Call(callee, args))) = body.first() {
            match callee.as_ref() {
                Expr::This => {
                    let vals = self.eval_args(env, args)?;
                    match self.find_ctor(env, owner, &vals) {
                        Some((o, m)) => {
                            self.exec_ctor(env, &o, this, &m, &vals)?;
                            // 正常是同类另一个构造器（o == owner）；落到祖先层时要补齐本层字段。
                            self.init_skipped_fields(env, owner, &o, this)?;
                        }
                        None => {
                            if vals.is_empty() {
                                self.invoke_default_ctor(env, owner, this)?;
                            } else {
                                return Err(format!("{owner} has no matching constructor"));
                            }
                        }
                    }
                    // 委托给同类构造器：字段初始化由被委托的那次执行负责，不能重复跑。
                    return self.exec_list(env, &body[1..]);
                }
                Expr::Super => {
                    let vals = self.eval_args(env, args)?;
                    let sup = self
                        .classes
                        .get(owner)
                        .and_then(|i| i.def.super_name.clone());
                    if let Some(sup) = sup {
                        match self.find_ctor(env, &sup, &vals) {
                            Some((o, m)) => {
                                self.exec_ctor(env, &o, this, &m, &vals)?;
                                // find_ctor 会越过 sup 直接命中更上层的祖先（构造器不继承，
                                // 但引擎允许这样写）：sup 到 o 之间没有 body 可执行的层
                                // 相当于用了编译器合成的默认构造器，字段初始化必须补上，
                                // 否则这些层的字段会一直是默认值。
                                self.init_skipped_fields(env, &sup, &o, this)?;
                            }
                            None => {
                                if vals.is_empty() {
                                    self.invoke_default_ctor(env, &sup, this)?;
                                } else {
                                    return Err(format!("{sup} has no matching constructor"));
                                }
                            }
                        }
                    }
                    // 父构造器返回后、本层 body 之前：初始化本层字段（JLS 8.6）。
                    self.init_own_fields(env, owner, this)?;
                    return self.exec_list(env, &body[1..]);
                }
                _ => {}
            }
        }
        // 隐式父类无参构造
        if let Some(sup) = self
            .classes
            .get(owner)
            .and_then(|i| i.def.super_name.clone())
        {
            if self.classes.contains_key(&sup) {
                self.invoke_default_ctor(env, &sup, this)?;
            }
        }
        self.init_own_fields(env, owner, this)?;
        self.exec_list(env, body)
    }

    // ------------------------------------------------------------ 方法

    fn exec_method(
        &mut self,
        env: &mut JNIEnv,
        owner: &str,
        this: &Value,
        m: &MethodDef,
        args: &[Value],
    ) -> Result<Value, String> {
        if m.is_abstract {
            return Err(format!(
                "java.lang.AbstractMethodError: {owner}.{}",
                m.name
            ));
        }
        self.enter()?;
        let mut scope = ScopeMap::default();
        bind_params(&mut scope, &m.params, m.varargs, args);
        self.scope_floors.push(self.scopes.len());
        self.scopes.push(Rc::new(RefCell::new(scope)));
        self.this_stack.push(this.clone());
        self.class_stack.push(owner.to_string());
        let r = self
            .exec_list(env, &m.body)
            .map_err(|e| format!("{e}\n    at {owner}.{}()", m.name));
        self.class_stack.pop();
        self.this_stack.pop();
        self.pop_scope(env);
        self.scope_floors.pop();
        self.leave();
        match r? {
            Flow::Return(v) => Ok(v),
            Flow::Normal => Ok(Value::Null),
            Flow::Break(_) | Flow::Continue(_) => {
                Err("break/continue not allowed in a method".to_string())
            }
            Flow::Yield(_) => Err("yield only allowed in a switch expression".to_string()),
        }
    }

    fn exec_static_method(
        &mut self,
        env: &mut JNIEnv,
        owner: &str,
        m: &MethodDef,
        args: &[Value],
    ) -> Result<Value, String> {
        self.enter()?;
        let mut scope = ScopeMap::default();
        bind_params(&mut scope, &m.params, m.varargs, args);
        // 与实例方法一致：压 scope_floors、替换 this。否则静态方法体沿作用域链
        // 读到调用方的局部变量，`this` 也会指向调用方的实例。
        self.scope_floors.push(self.scopes.len());
        self.scopes.push(Rc::new(RefCell::new(scope)));
        self.this_stack.push(Value::ScriptObj(self.script_this.clone()));
        self.class_stack.push(owner.to_string());
        let r = self
            .exec_list(env, &m.body)
            .map_err(|e| format!("{e}\n    at {owner}.{}()", m.name));
        self.class_stack.pop();
        self.this_stack.pop();
        self.pop_scope(env);
        self.scope_floors.pop();
        self.leave();
        match r? {
            Flow::Return(v) => Ok(v),
            Flow::Normal => Ok(Value::Null),
            Flow::Break(_) | Flow::Continue(_) => {
                Err("break/continue not allowed in a method".to_string())
            }
            Flow::Yield(_) => Err("yield only allowed in a switch expression".to_string()),
        }
    }

    fn exec_func(
        &mut self,
        env: &mut JNIEnv,
        f: &FuncDef,
        args: &[Value],
    ) -> Result<Value, String> {
        self.enter()?;
        let mut scope = ScopeMap::default();
        bind_params(&mut scope, &f.params, f.varargs, args);
        // 顶层函数不是在调用方的作用域里执行的：压 scope_floors 切断对调用方
        // 局部变量的访问，`this` 换成全局脚本实例（与顶层 this 一致）。
        self.scope_floors.push(self.scopes.len());
        self.scopes.push(Rc::new(RefCell::new(scope)));
        self.this_stack.push(Value::ScriptObj(self.script_this.clone()));
        let r = self
            .exec_list(env, &f.body)
            .map_err(|e| format!("{e}\n    at {}()", f.name));
        self.this_stack.pop();
        self.pop_scope(env);
        self.scope_floors.pop();
        self.leave();
        match r? {
            Flow::Return(v) => Ok(v),
            Flow::Normal => Ok(Value::Null),
            Flow::Break(_) | Flow::Continue(_) => {
                Err("break/continue not allowed in a function".to_string())
            }
            Flow::Yield(_) => Err("yield only allowed in a switch expression".to_string()),
        }
    }

    fn instance_string(&mut self, env: &mut JNIEnv, inst: &Rc<RefCell<ScriptInstance>>) -> String {
        let (class, name_field) = {
            let b = inst.borrow();
            (b.class.clone(), b.fields.get("__name").cloned())
        };
        if class == SCRIPT_THIS {
            return "script".to_string();
        }
        if let Some((owner, m)) = self.find_method_owner(env, &class, "toString", &[]) {
            if m.params.is_empty() {
                let this = Value::ScriptObj(inst.clone());
                if let Ok(v) = self.exec_method(env, &owner, &this, &m, &[]) {
                    return display(env, &v);
                }
            }
        }
        if self.class_is_record(&class) {
            let comps = self.record_components(&class);
            return self.record_string(env, inst, &comps);
        }
        // 只有枚举的 `toString()` 是常量名（`Enum.toString` 返回 name），
        // 普通类不受用户手工设置的 `__name` 字段影响。
        if self.is_enum_class(&class) {
            if let Some(Value::Str(s)) = name_field {
                return s.to_string();
            }
        }
        format!("{}@{:x}", class, Rc::as_ptr(inst) as usize)
    }

    fn class_is_record(&self, class: &str) -> bool {
        self.classes
            .get(class)
            .map(|i| i.def.is_record)
            .unwrap_or(false)
    }

    fn record_components(&self, class: &str) -> Vec<String> {
        self.classes
            .get(class)
            .map(|i| i.def.components.clone())
            .unwrap_or_default()
    }

    /// 构造完成后把 record 组件按声明类型对齐，保证 `record R(long v)` 的 `v` 是 Long。
    /// 显式/紧凑构造器可能写入与声明类型不一致的值，这里统一收口。
    fn coerce_record_components(&mut self, class: &str, inst: &Rc<RefCell<ScriptInstance>>) {
        let pairs: Vec<(String, TypeRef)> = match self.classes.get(class) {
            Some(i) if i.def.is_record => i
                .def
                .components
                .iter()
                .cloned()
                .zip(i.def.component_types.iter().cloned())
                .collect(),
            _ => return,
        };
        let mut b = inst.borrow_mut();
        for (name, ty) in pairs {
            if let Some(v) = b.fields.get(&name).cloned() {
                b.fields.insert(name, coerce_decl(&ty, v));
            }
        }
    }

    /// record 的内建 toString：`Name[a=1, b=2]`
    fn record_string(
        &mut self,
        env: &mut JNIEnv,
        inst: &Rc<RefCell<ScriptInstance>>,
        comps: &[String],
    ) -> String {
        let class = inst.borrow().class.clone();
        let mut parts = Vec::with_capacity(comps.len());
        for c in comps {
            let v = inst
                .borrow()
                .fields
                .get(c)
                .cloned()
                .unwrap_or(Value::Null);
            parts.push(format!("{}={}", c, self.stringify(env, &v)));
        }
        format!("{}[{}]", class, parts.join(", "))
    }

    fn record_hash(
        &mut self,
        env: &mut JNIEnv,
        inst: &Rc<RefCell<ScriptInstance>>,
        comps: &[String],
    ) -> i64 {
        // Java 的 record hashCode 是 int 运算：每步 31*h + 组件哈希，溢出按 32 位回绕。
        let mut h: i32 = 0;
        for c in comps {
            let v = inst
                .borrow()
                .fields
                .get(c)
                .cloned()
                .unwrap_or(Value::Null);
            let hv = match &v {
                Value::Null => 0,
                Value::Bool(b) => {
                    if *b {
                        1231
                    } else {
                        1237
                    }
                }
                Value::Int(i) | Value::Byte(i) | Value::Short(i) => *i,
                // Java 的 Long.hashCode：(int)(v ^ (v >>> 32))，是 32 位值。
                Value::Long(i) => {
                    let u = *i as u64;
                    ((u ^ (u >> 32)) as u32) as i32 as i64
                }
                Value::Char(ch) => *ch as i64,
                // Java 的 Double.hashCode：doubleToLongBits 归一 NaN 后，
                // 取 (int)(bits ^ (bits >>> 32))，是 32 位值。
                Value::Float(f) => {
                    let bits = if f.is_nan() {
                        0x7ff8_0000_0000_0000u64
                    } else {
                        f.to_bits()
                    };
                    ((bits ^ (bits >> 32)) as u32) as i32 as i64
                }
                // Java 的 Float.hashCode 走 floatToIntBits：所有 NaN 统一成 0x7fc00000。
                // to_bits 会保留 NaN payload，不同来源的 NaN 哈希会不一致。
                Value::Float32(f) => {
                    if f.is_nan() {
                        0x7fc0_0000
                    } else {
                        f.to_bits() as i64
                    }
                }
                Value::Str(s) => string_hash(s),
                other => string_hash(&self.stringify(env, other)),
            };
            h = h.wrapping_mul(31).wrapping_add(hv as i32);
        }
        h as i64
    }

    fn call_static_script(
        &mut self,
        env: &mut JNIEnv,
        class_name: &str,
        method: &str,
        vals: &[Value],
    ) -> Result<Option<Value>, String> {
        let key = match self.script_class_name(class_name) {
            Some(k) => k,
            None => return Ok(None),
        };
        let class = key.as_str();
        if let Some((owner, m)) = self.find_static_method(env, class, method, vals) {
            let v = self.exec_static_method(env, &owner, &m, vals)?;
            return Ok(Some(v));
        }
        if self.is_enum_class(class) {
            match method {
                "values" => {
                    let names: Vec<String> = self
                        .classes
                        .get(class)
                        .map(|i| i.def.enum_consts.iter().map(|e| e.name.clone()).collect())
                        .unwrap_or_default();
                    let mut out = Vec::with_capacity(names.len());
                    for n in names {
                        if let Some(v) = self.get_static(class, &n) {
                            out.push(v);
                        }
                    }
                    return Ok(Some(Value::Array(ArrayVal::typed(out, class))));
                }
                "valueOf" => {
                    let want = match vals.first() {
                        Some(Value::Str(s)) => s.to_string(),
                        Some(Value::Null) | None => {
                            return Err("java.lang.NullPointerException".to_string())
                        }
                        Some(other) => display(env, other),
                    };
                    let names: Vec<String> = self
                        .classes
                        .get(class)
                        .map(|i| i.def.enum_consts.iter().map(|e| e.name.clone()).collect())
                        .unwrap_or_default();
                    for n in names {
                        if n == want {
                            if let Some(v) = self.get_static(class, &n) {
                                return Ok(Some(v));
                            }
                        }
                    }
                    // 与 `Enum.valueOf` 一致：常量不存在是参数错误，不能静默返回 null，
                    // 否则调用方会在更远处拿到 NPE，丢失真正的原因。
                    return Err(format!(
                        "java.lang.IllegalArgumentException: No enum constant {}.{want}",
                        class.replace('$', ".")
                    ));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// lambda / 匿名类方法捕获作用域链：栈上帧原样共享（bsh 语义），
    /// 进行中循环的变量额外收进一个私有快照帧放到捕获链最内层（当轮的值）。
    /// 嵌套循环按登记顺序写入，内层变量覆盖同名的外层变量。
    fn capture_frames(&self) -> Vec<Rc<RefCell<ScopeMap>>> {
        let mut captured: Vec<_> = self.scopes.iter().cloned().collect();
        if !self.loop_snaps.is_empty() {
            let mut snap = ScopeMap::default();
            for b in &self.loop_snaps {
                match b {
                    LoopSnap::Named { name, src } => {
                        let v = src.borrow().get(name).cloned().unwrap_or(Value::Null);
                        snap.insert(name.clone(), v);
                    }
                    LoopSnap::Frame(f) => {
                        let f = f.borrow();
                        for (k, v) in f.entries() {
                            snap.insert(Rc::from(k), v.clone());
                        }
                    }
                }
            }
            captured.push(Rc::new(RefCell::new(snap)));
        }
        captured
    }

    fn call_closure(
        &mut self,
        env: &mut JNIEnv,
        c: &Rc<Closure>,
        vals: &[Value],
    ) -> Result<Value, String> {
        self.enter()?;
        let mut scope = ScopeMap::default();
        bind_params(&mut scope, &c.params, false, vals);
        // 顶层作用域固定留在 `scopes[0]`（挂起/恢复、宿主 setGlobal 都依赖这一点），
        // 闭包只替换它上面的帧，返回前再原样接回去。
        // 捕获帧就是创建闭包时的那几份作用域（Rc 共享），闭包体里的读写直接生效，
        // 不做快照也不写回。
        if self.scopes.is_empty() {
            self.scopes.push(new_scope());
        }
        let saved_tail = self.scopes.split_off(1);
        self.scopes.extend(c.captured.iter().skip(1).cloned());
        // 捕获帧固定从 `scopes[1]` 起，变量查找的下界也必须跟着改成 1：
        // 否则沿用的仍是调用方函数帧的下标，嵌套两层以上调用时捕获帧被整段跳过，
        // 闭包里读到的是 Undefined variable。
        let saved_floors = std::mem::replace(&mut self.scope_floors, vec![1]);
        let saved_this = std::mem::replace(
            &mut self.this_stack,
            match &c.this_obj {
                Some(v) => vec![v.clone()],
                None => Vec::new(),
            },
        );
        let saved_class = std::mem::replace(
            &mut self.class_stack,
            match &c.this_class {
                Some(v) => vec![v.clone()],
                None => Vec::new(),
            },
        );
        self.scopes.push(Rc::new(RefCell::new(scope)));
        let r: Result<Value, String> = match c.body.as_ref() {
            LambdaBody::Expr(e) => self.eval(env, e),
            LambdaBody::Block(b) => match self.exec_list(env, b) {
                Ok(Flow::Return(v)) => Ok(v),
                Ok(_) => Ok(Value::Null),
                Err(e) => Err(e),
            },
        };
        // 只对本次调用的形参帧做弹出处理。捕获帧仍由闭包持有，并不是真的销毁，
        // 直接从栈上摘掉即可；逐帧重跑一遍弹出检查只是重复劳动
        // （代理交给 Java 时就已标记，不存在「帧弹出后才需要弱化」的情况）。
        self.pop_scope_inner(Some(&mut *env));
        self.scopes.truncate(1);
        self.scopes.extend(saved_tail);
        self.scope_floors = saved_floors;
        self.this_stack = saved_this;
        self.class_stack = saved_class;
        self.leave();
        r
    }

    /// 弹出栈顶作用域帧，并处理「代理存在自己闭包捕获的帧里」的自环：
    /// 闭包持有帧、帧又持有代理，代理的引用计数永远到不了零，钩子不会触发。
    /// 只有捕获这一帧的闭包恰好就是帧里存着代理的那些（没有别的闭包能再读到它）时，
    /// 才把这些绑定清掉；否则一律保留，宁可多留。
    fn pop_scope(&mut self, env: &mut JNIEnv) {
        self.pop_scope_inner(Some(env));
    }

    fn pop_scope_inner(&mut self, env: Option<&mut JNIEnv>) {
        let Some(frame) = self.scopes.pop() else {
            return;
        };
        let mut ids: Vec<(String, usize)> = Vec::new();
        {
            let s = frame.borrow();
            for (name, v) in s.entries() {
                let Value::Obj(g) = v else { continue };
                let Some(id) = g.proxy_id() else { continue };
                if self.lambdas.get(&id).is_some_and(|c| {
                    c.captured.iter().any(|sc| Rc::ptr_eq(sc, &frame))
                }) {
                    ids.push((name.to_string(), id));
                }
            }
        }
        // 本地 `frame` 占一份，其余份额都来自捕获这一帧的闭包（每个闭包一份）。
        let distinct: HashSet<usize> = ids.iter().map(|(_, id)| *id).collect();
        if distinct.is_empty() || distinct.len() + 1 != Rc::strong_count(&frame) {
            return;
        }
        // 捕获这一帧的闭包如果在帧结束后还活着（代理已交给 Java，或代理 / 裸闭包被帧外的
        // 变量持有），它的回调还要读这一帧，这时整帧都不能清。
        // 下面几步都要按代理 id 查「帧内出现次数」「是否被帧外持有」，原先每个 id 都重扫一遍
        // 全部绑定；这里改成先一趟统计，再按 id 直接查。
        let survives = {
            let s = frame.borrow();
            let (in_frame, bare) = count_frame_bindings(&s);
            let escaped = escaped_proxies(&s, &distinct, &in_frame);
            distinct.iter().any(|id| {
                if self.pinned_lambdas.contains(id) {
                    return true;
                }
                let Some(c) = self.lambdas.get(id) else {
                    return true;
                };
                if escaped.contains(id) {
                    return true;
                }
                let key = Rc::as_ptr(c) as usize;
                Rc::strong_count(c) > 1 + bare.get(&key).copied().unwrap_or(0)
            })
        };
        if survives {
            // 帧只被闭包保住时，弱化已逃逸、且只被这一帧持有的代理：Java 不再持有它之后
            // 可以回收，eval 结束时 Rust 据此释放闭包和这一帧（见 collect_weak_lambdas）。
            // 被帧外变量持有的代理不弱化，避免脚本变量读到的代理对象被换成重建的新对象。
            let weak: Vec<crate::java::ObjRef> = {
                let s = frame.borrow();
                let (in_frame, _) = count_frame_bindings(&s);
                let escaped = escaped_proxies(&s, &distinct, &in_frame);
                s.entries()
                    .filter_map(|(_, v)| match v {
                        Value::Obj(g) => {
                            let id = g.proxy_id()?;
                            (self.pinned_lambdas.contains(&id) && !escaped.contains(&id))
                                .then(|| g.clone())
                        }
                        _ => None,
                    })
                    .collect()
            };
            let Some(env) = env else { return };
            for g in weak {
                g.weaken(env);
            }
            return;
        }
        let dropped: Vec<Value> = {
            let mut s = frame.borrow_mut();
            ids.iter()
                .filter_map(|(name, _)| s.assign(name, Value::Null))
                .collect()
        };
        // 在不借用 self 的时候丢：代理归零会进钩子改 lambda 表。
        drop(dropped);
    }

    /// 从栈顶弹到只剩 `keep` 帧，每一帧都走 [`Self::pop_scope`]。
    fn pop_scopes_to(&mut self, keep: usize, mut env: Option<&mut JNIEnv>) {
        while self.scopes.len() > keep {
            self.pop_scope_inner(env.as_deref_mut());
        }
    }

    /// 分配一个不会复用的 lambda id（Java 侧代理会把它带到后续 eval）。
    fn new_lambda_id(&mut self) -> i64 {
        self.next_lambda_id += 1;
        self.next_lambda_id
    }

    /// 继承 Java 类（匿名或命名脚本类）：宿主动态生成真实子类，方法回调按 token 回到脚本闭包。
    ///
    /// `script_class` 是这个实例在脚本侧的类名：匿名写法是 `父类$anon`，命名类就是类名本身。
    /// 顺序不能调整：token → 脚本实例 → 空闭包集 → 生成子类 → 字段初始化 → 闭包。
    /// 闭包必须等 `makeSubclass` 返回后再注册，否则 `this_obj` 拿到的是没有
    /// `java_handle` 的壳，回调里 `this.xxx()` 会查不到 Java 成员。
    fn new_java_subclass(
        &mut self,
        env: &mut JNIEnv,
        full: &str,
        script_class: String,
        vals: Vec<Value>,
        def: &ClassDef,
    ) -> Result<Value, String> {
        let token = java::new_subclass_token();
        self.java_super_names
            .insert(script_class.clone(), full.to_string());
        // 匿名类的方法体要登记进类表：脚本侧按名字调用它的方法（包括没有重写
        // 父类的新增方法）时先走脚本方法，查不到才落到 Java 实例上。
        // 命名类在声明时已经登记，这里不能覆盖（会丢静态字段）。
        self.classes.entry(script_class.clone()).or_insert_with(|| ClassInfo {
            def: def.clone(),
            statics: HashMap::new(),
            inited: false,
        });
        let inst = Rc::new(RefCell::new(ScriptInstance {
            class: script_class,
            fields: HashMap::new(),
            java_handle: None,
        }));
        {
            let outer = match self.this_stack.last() {
                Some(Value::ScriptObj(o)) if o.borrow().class.contains("$anon") => {
                    Some(Value::ScriptObj(o.clone()))
                }
                _ => None,
            };
            let mut b = inst.borrow_mut();
            for f in def.fields.iter().filter(|f| !f.is_static) {
                b.fields.insert(f.name.clone(), field_default(&f.ty));
            }
            if let Some(o) = outer {
                b.fields.insert("__outer".to_string(), o);
            }
        }
        // 构造器执行期间的 Java 回调查不到闭包，只能走「默认值 + onError」。
        let session = java::current_session();
        java::register_subclass(token, session);
        let methods: Vec<String> = def
            .methods
            .iter()
            .filter(|m| !m.is_static)
            .map(|m| m.name.clone())
            .collect();
        let obj = match java::make_subclass(env, session, full, "", &methods, token, &vals) {
            Ok(v) => v,
            Err(e) => {
                java::unregister_subclass(token);
                return Err(e);
            }
        };
        let handle = match obj {
            Value::Obj(g) => g,
            _ => {
                java::unregister_subclass(token);
                return Err(format!("cannot instantiate a subclass of {full}"));
            }
        };
        // 匿名继承类的实例句柄，不是 lambda 代理；要跨调用长期持有，取全局引用。
        inst.borrow_mut().java_handle = Some(handle.to_global(env)?);
        java::bind_subclass_instance(token, &inst);
        // 字段初始化表达式在 `this` 指向新实例的作用域里求值。
        let inits: Vec<FieldDef> = def
            .fields
            .iter()
            .filter(|f| !f.is_static && f.init.is_some())
            .cloned()
            .collect();
        self.this_stack.push(Value::ScriptObj(inst.clone()));
        let mut init_err = None;
        for f in &inits {
            if let Some(e) = &f.init {
                match self.eval(env, e) {
                    Ok(v) => {
                        let v = coerce_decl(&f.ty, v);
                        inst.borrow_mut().fields.insert(f.name.clone(), v);
                    }
                    Err(e) => {
                        init_err = Some(e);
                        break;
                    }
                }
            }
        }
        self.this_stack.pop();
        if let Some(e) = init_err {
            java::unregister_subclass(token);
            return Err(e);
        }
        let mut table = HashMap::new();
        for m in def.methods.iter().filter(|m| !m.is_static) {
            let id = self.new_lambda_id();
            let c = Rc::new(Closure {
                id,
                params: m.params.clone(),
                body: Rc::new(self.clone_method_body(&m.body)),
                captured: self.capture_frames(),
                this_obj: Some(Value::ScriptObj(inst.clone())),
                this_class: Some(inst.borrow().class.clone()),
            });
            self.lambdas.insert(id as usize, c);
            self.pinned_lambdas.insert(id as usize);
            // 键带参数个数，同名重载才能各自命中（与 SubclassGen.emitOverride 的键一致）。
            // 同参数个数、只有类型不同的重载仍会冲突，属已知限制（见 0.2.4 文档）。
            table.insert(format!("{}#{}", m.name, m.params.len()), id as usize);
        }
        java::set_subclass_methods(token, table);
        // `instance_init` 回放（字段初始化块与源码顺序交织）属于 P1，P0 暂不执行。
        Ok(Value::ScriptObj(inst))
    }

    /// 把方法体拷贝成闭包体，行号表条目对应到拷贝后的新地址。
    fn clone_method_body(&mut self, body: &[Stmt]) -> LambdaBody {
        let owned = body.to_vec();
        let mut entries = Vec::new();
        remap_cloned_lines(body, &owned, &self.block_lines, &mut entries);
        self.block_lines.extend(entries);
        LambdaBody::Block(owned)
    }

    /// 供 JNI 回调：按注册 id 调用脚本 lambda。
    pub fn call_lambda_by_id(
        &mut self,
        env: &mut JNIEnv,
        id: usize,
        vals: &[Value],
    ) -> Result<Value, String> {
        let c = self
            .lambdas
            .get(&id)
            .cloned()
            .ok_or_else(|| "lambda is no longer valid".to_string())?;
        self.call_closure(env, &c, vals)
    }

    /// 供 JNI 回调：按负 id 调用方法引用（`String::toUpperCase` 等）。
    pub fn call_method_ref_by_id(
        &mut self,
        env: &mut JNIEnv,
        id: i64,
        vals: &[Value],
    ) -> Result<Value, String> {
        let (target, name) =
            java::method_ref_by_id(id).ok_or_else(|| "method reference is no longer valid".to_string())?;
        self.call_method_ref(env, &target, &name, vals)
    }

    /// 供 JNI 回调：按注册 id 调用脚本实例方法（接口代理使用）。
    pub fn call_script_obj_by_id(
        &mut self,
        env: &mut JNIEnv,
        id: i64,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        let v = java::script_obj_by_id(id).ok_or_else(|| "script object is no longer valid".to_string())?;
        self.invoke_value_method(env, &v, name, vals)
    }

    /// 调用一个方法引用。
    ///
    /// 目标为 `ClassRef` 时可能是静态方法（`Integer::parseInt`），
    /// 也可能是无限定的实例方法（`String::toUpperCase`，首参为接收者）。
    fn call_method_ref(
        &mut self,
        env: &mut JNIEnv,
        target: &Value,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        if let Value::ClassRef(c) = target {
            let c = c.clone();
            // 构造器引用：`ArrayList::new`。
            if name == "new" {
                return self.create_instance(env, &c, vals);
            }
            if self.classes.contains_key(&c) {
                self.ensure_inited(env, &c)?;
            }
            if let Some(v) = self.call_static_script(env, &c, name, vals)? {
                return Ok(v);
            }
            let full = self.resolve_class_name(env, &c);
            if let Some(r) = java::call_static_if_present(env, &full, name, vals) {
                return r;
            }
            // 无限定实例方法引用：第一个实参是接收者
            if let Some((first, rest)) = vals.split_first() {
                return self.invoke_value_method(env, first, name, rest);
            }
            return java::call_static(env, &full, name, vals);
        }
        // Java 类的 `.class` 求值为真实 Class 对象，构造器引用需要先取类名。
        if name == "new" {
            if let Value::Obj(_) = target {
                if let Value::Str(c) = self.invoke_value_method(env, target, "getName", &[])? {
                    return self.create_instance(env, &c, vals);
                }
            }
        }
        self.invoke_value_method(env, target, name, vals)
    }

    fn call_value(
        &mut self,
        env: &mut JNIEnv,
        v: &Value,
        vals: &[Value],
    ) -> Result<Value, String> {
        match v {
            Value::Lambda(c) => {
                let c = c.clone();
                self.call_closure(env, &c, vals)
            }
            Value::MethodRef(target, name) => {
                let t = target.as_ref().clone();
                let n = name.clone();
                self.call_method_ref(env, &t, &n, vals)
            }
            _ => Err("value is not callable".to_string()),
        }
    }

    // ------------------------------------------------------------ 语句

    fn exec_list(&mut self, env: &mut JNIEnv, stmts: &[Stmt]) -> Rt {
        for (i, s) in stmts.iter().enumerate() {
            // 宿主在阻塞调用期间销毁了会话：帧已丢弃，剩余语句不再执行。
            if self.is_closed() {
                return Err("interpreter session closed".to_string());
            }
            match self.exec_stmt(env, s) {
                Ok(Flow::Normal) => {}
                Ok(other) => return Ok(other),
                // 最内层出错语句已经有行号时不再叠加外层的。
                Err(e) if e.contains("(at line ") => return Err(e),
                Err(e) => {
                    let lines = self.block_lines.get(&(stmts.as_ptr() as usize));
                    return Err(match lines.and_then(|l| l.get(i)) {
                        Some(l) => format!("{e} (at line {l})"),
                        None => e,
                    });
                }
            }
            // 顶层两条语句之间把日志送出去；循环体内部不冲，避免退化成逐行跨桥。
            if self.scopes.len() <= 1 {
                self.flush_out(env);
            }
        }
        Ok(Flow::Normal)
    }

    /// 执行脚本顶层语句列表，出错时带上该语句的起始行号。
    fn exec_top_list(&mut self, env: &mut JNIEnv, stmts: &[Stmt], lines: &[usize]) -> Rt {
        for (i, s) in stmts.iter().enumerate() {
            // 宿主在阻塞调用期间销毁了会话：帧已丢弃，剩余语句不再执行。
            if self.is_closed() {
                return Err("interpreter session closed".to_string());
            }
            match self.exec_stmt(env, s) {
                Ok(Flow::Normal) => {}
                Ok(other) => return Ok(other),
                // 体内语句已经带了行号时不再叠加顶层语句的行号。
                Err(e) if e.contains("(at line ") => return Err(e),
                Err(e) => {
                    return Err(match lines.get(i) {
                        Some(l) => format!("{e} (at line {l})"),
                        None => e,
                    });
                }
            }
            // 顶层两条语句之间把日志送出去；循环体内部不冲，避免退化成逐行跨桥。
            if self.scopes.len() <= 1 {
                self.flush_out(env);
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_block(&mut self, env: &mut JNIEnv, stmts: &[Stmt]) -> Rt {
        self.scopes.push(new_scope());
        let r = self.exec_list(env, stmts);
        self.pop_scope(env);
        r
    }

    fn declare_last(&mut self, name: &str, v: Value) {
        if let Some(mut scope) = self.scopes.last_mut().map(|s| s.borrow_mut()) {
            scope.insert(name.to_string(), v);
        }
    }

    /// 声明一个带类型的局部变量：值按声明类型收口，类型记入作用域供后续赋值使用。
    fn declare_last_typed(
        &mut self,
        env: &mut JNIEnv,
        name: &str,
        ty: &TypeRef,
        v: Value,
    ) -> Result<(), String> {
        let v = self.coerce_decl_java(env, ty, v)?;
        if let Some(mut scope) = self.scopes.last_mut().map(|s| s.borrow_mut()) {
            scope.insert_decl(name.to_string(), ty, v);
        }
        Ok(())
    }

    /// 脚本接口（含它继承的脚本接口）里的全部抽象方法。
    fn script_iface_sams(
        &self,
        iface: &str,
        seen: &mut Vec<String>,
        out: &mut Vec<Rc<MethodDef>>,
    ) {
        if seen.iter().any(|s| s == iface) {
            return;
        }
        seen.push(iface.to_string());
        let Some(info) = self.classes.get(iface) else {
            return;
        };
        for m in &info.def.methods {
            if m.is_abstract && !m.is_static {
                out.push(m.clone());
            }
        }
        for i in &info.def.interfaces {
            self.script_iface_sams(i, seen, out);
        }
    }

    /// 脚本接口里与 lambda 参数个数匹配的抽象方法（SAM）。
    ///
    /// `arity` 为 `None` 表示方法引用：没有形参表，取第一个抽象方法即可。
    fn script_iface_sam(&self, iface: &str, arity: Option<usize>) -> Option<Rc<MethodDef>> {
        let mut sams = Vec::new();
        self.script_iface_sams(iface, &mut Vec::new(), &mut sams);
        match arity {
            Some(n) => sams
                .iter()
                .find(|m| m.params.len() == n || (m.varargs && n + 1 >= m.params.len()))
                .cloned(),
            None => sams.first().cloned(),
        }
    }

    /// 把 lambda / 方法引用包成「实现脚本 interface 的脚本对象」。
    ///
    /// 脚本 interface 没有对应的 `java.lang.Class`，交给 Java 的 LambdaMetafactory
    /// （`JavaBridge.makeProxy`）必然报「Class or variable not found」。这里复用
    /// `new SF(){ ... }` 的运行时表示：登记一个 interfaces 指向脚本接口的合成类，
    /// 闭包挂在实例的保留字段上，SAM 调用直接转给闭包；`instanceof` / 强转
    /// 走普通脚本对象的 `script_is_a`。
    fn lambda_to_script_interface(&mut self, v: &Value, iface: &str) -> Result<Value, String> {
        let arity = match v {
            Value::Lambda(c) => Some(c.params.len()),
            _ => None,
        };
        let sam = self.script_iface_sam(iface, arity).ok_or_else(|| {
            format!("This lambda can't be converted to {iface}")
        })?;
        let key = format!("{iface}$lambda");
        if !self.classes.contains_key(&key) {
            self.classes.insert(
                key.clone(),
                ClassInfo {
                    def: ClassDef {
                        name: key.clone(),
                        kind: ClassKind::Class,
                        type_params: Vec::new(),
                        super_name: None,
                        interfaces: vec![iface.to_string()],
                        super_type: None,
                        interface_types: Vec::new(),
                        fields: Vec::new(),
                        methods: Vec::new(),
                        ctors: Vec::new(),
                        enum_consts: Vec::new(),
                        static_init: Vec::new(),
                        instance_init: Vec::new(),
                        is_record: false,
                        components: Vec::new(),
                        component_types: Vec::new(),
                        is_sealed: false,
                        permits: Vec::new(),
                        is_non_sealed: false,
                        is_final: false,
                        is_static: false,
                        nested: Vec::new(),
                        annotations: Vec::new(),
                    },
                    statics: HashMap::new(),
                    inited: true,
                },
            );
        }
        let rc = Rc::new(RefCell::new(ScriptInstance {
            class: key,
            fields: HashMap::new(),
            java_handle: None,
        }));
        {
            let mut b = rc.borrow_mut();
            b.fields.insert("__lambda".to_string(), v.clone());
            b.fields.insert("__lambda_sam".to_string(), Value::Str(sam.name.clone().into()));
        }
        Ok(Value::ScriptObj(rc))
    }

    /// 声明 / 赋值期的类型收口：数值收窄拓宽之外，还要把脚本 lambda 变成声明类型的代理。
    ///
    /// 对标 bsh：`BshLambda` 在 cast / assignment 时调 `convertTo(target)` 得到真实实现；
    /// 只有落到 `Object`（或没有声明类型）时才保持原始 lambda。目标不是函数式接口、
    /// 或参数个数对不上时**抛错**（bsh 的 `convertTo` 抛
    /// `This BshLambda can't be converted to X`），不能静默留一个原始 lambda。
    fn coerce_decl_java(
        &mut self,
        env: &mut JNIEnv,
        ty: &TypeRef,
        v: Value,
    ) -> Result<Value, String> {
        let v = coerce_decl(ty, v);
        if ty.dims > 0 || !matches!(v, Value::Lambda(_) | Value::MethodRef(_, _)) {
            return Ok(v);
        }
        if matches!(raw_simple(&ty.raw), "Object" | "var") {
            return Ok(v);
        }
        // 脚本层 interface：没有 Java Class，不能交给 LambdaMetafactory 生成代理。
        if let Some(key) = self.script_class_name(&ty.raw) {
            if self.classes.get(&key).map(|i| i.def.kind) == Some(ClassKind::Interface) {
                return self.lambda_to_script_interface(&v, &key);
            }
        }
        let full = self.resolve_class_name(env, &ty.raw);
        let arity = java::functional_arity(env, &full);
        let fits = match &v {
            Value::Lambda(c) => arity >= 0 && arity as usize == c.params.len(),
            _ => arity >= 0,
        };
        if !fits {
            let shown = self.display_type_name(env, &full);
            return Err(format!("This lambda can't be converted to {shown}"));
        }
        self.proxy_for(env, &v, &full)
            .ok_or_else(|| format!("This lambda can't be converted to {full}"))
    }

    /// 报错里展示的类名：能解析成真实 Class 就用它的全名（`String` → `java.lang.String`），
    /// 否则原样返回。对齐 bsh 的 `Types.typeString`。
    fn display_type_name(&mut self, env: &mut JNIEnv, name: &str) -> String {
        if let Ok(v @ Value::Obj(_)) = java::class_object(env, name) {
            if let Ok(Value::Str(s)) = java::invoke(env, &v, "getName", &[]) {
                return s.to_string();
            }
        }
        name.to_string()
    }

    /// 把 lambda / 方法引用包成指定接口的代理；不是这两类值或生成失败时返回 None。
    fn proxy_for(&mut self, env: &mut JNIEnv, v: &Value, full: &str) -> Option<Value> {
        let id = match v {
            Value::Lambda(c) => {
                // 求值 lambda 时不注册，只在真正交给 Java 时登记。
                self.lambdas.insert(c.id as usize, c.clone());
                c.id
            }
            Value::MethodRef(t, n) => java::register_method_ref(env, (**t).clone(), n.clone()),
            _ => return None,
        };
        let proxy = match java::make_proxy(env, java::current_session(), id, full) {
            Ok(v) => v,
            Err(_) => {
                // 代理没建出来就不会有钩子来收尾，这里自己把登记撤掉。
                self.lambdas.remove(&(id as usize));
                return None;
            }
        };
        // 闭包捕获的作用域帧会存进这个代理，登记表 → 闭包 → 帧 → 代理的环靠
        // 代理的 Rust 引用计数来收尾：最后一个 Value 释放时闭包出表。
        match proxy {
            Value::Obj(g) => Some(Value::Obj(g.with_proxy_hook(
                id as usize,
                matches!(v, Value::Lambda(_)).then(|| full.to_string()),
            ))),
            other => Some(other),
        }
    }

    /// lambda 代理的最后一个 Rust 引用没了：没逃逸过的闭包出表，帧和全局引用随之释放。
    fn take_releasable_lambda(&mut self, id: usize) -> Option<Rc<Closure>> {
        if self.pinned_lambdas.contains(&id) {
            return None;
        }
        self.lambdas.remove(&id)
    }

    /// eval 结束：Java 已回收的弱化代理，其闭包出表，闭包保住的帧随之释放。
    ///
    /// 只在「代理所在的帧只被这个闭包持有、帧里的代理引用也没被别处拿走」时释放：
    /// 否则帧还会留着，脚本仍可能读到该变量并重建代理，闭包必须留在表里。
    pub fn collect_weak_lambdas(&mut self, env: &mut JNIEnv) {
        let pairs = java::handle_collect_weak(env, java::current_session());
        for (id, _slot) in pairs {
            let releasable = self
                .lambdas
                .get(&id)
                .is_some_and(|c| self.proxy_frame_only_held_by(id, c));
            if releasable {
                drop(self.lambdas.remove(&id));
                // 闭包出表了，pin 标记才一并去掉。闭包还留在表里时必须保持 pin：
                // 同一个闭包可能还有另一个没被回收的代理，去掉 pin 后它会被提前出表，
            // Java 再回调就是 `lambda is no longer valid`。
                self.pinned_lambdas.remove(&id);
            }
        }
    }

    /// 删掉实例已全部销毁的匿名接口类定义（见 `anon_live`）。每次 eval 结束时调用。
    pub fn prune_anon_classes(&mut self) {
        let mut dead = Vec::new();
        self.anon_live.retain(|key, live| {
            live.retain(|w| w.strong_count() > 0);
            if live.is_empty() {
                dead.push(key.clone());
                false
            } else {
                true
            }
        });
        for key in dead {
            self.classes.remove(&key);
        }
    }

    /// 闭包 `c` 捕获的帧里存着代理 `id` 的那（几）帧，是否都只被 `c` 自己持有，
    /// 且帧里的代理引用计数为 1（没有变量在帧外拿着它）。
    fn proxy_frame_only_held_by(&self, id: usize, c: &Rc<Closure>) -> bool {
        let mut found = false;
        for f in &c.captured {
            let only = {
                let s = f.borrow();
                let mut only = true;
                for (_, v) in s.entries() {
                    if let Value::Obj(g) = v {
                        if g.proxy_id() == Some(id) {
                            found = true;
                            only &= g.ref_count() == 1;
                        }
                    }
                }
                only
            };
            if found {
                return only && Rc::strong_count(f) == 1;
            }
        }
        found
    }

    /// 读取顶层脚本变量（顶层 `this.x` 使用）。
    fn global_get(&self, name: &str) -> Option<Value> {
        self.scopes
            .first()
            .and_then(|s| s.borrow().get(name).cloned())
    }

    /// 当前是否在脚本顶层（`this` 指向脚本自身对象）。
    fn at_script_top(&self) -> bool {
        matches!(
            self.this_stack.last(),
            Some(Value::ScriptObj(rc)) if rc.borrow().class == SCRIPT_THIS
        )
    }

    /// 顶层 `this` 的 BeanShell 风格内建方法（参数已求值）。
    ///
    /// 返回 `None` 表示不是内建方法，调用方继续走原有查找。
    fn script_this_builtin(
        &mut self,
        env: &mut JNIEnv,
        rc: &Rc<RefCell<ScriptInstance>>,
        name: &str,
        vals: &[Value],
    ) -> Option<Result<Value, String>> {
        match name {
            "eval" => Some(self.eval_source(env, vals)),
            "getClassLoader" => Some(self.script_this_class_loader(env)),
            "getNameSpace" => Some(self.script_this_name_space(env)),
            "invokeMethod" => Some(self.script_this_invoke_method(env, vals)),
            "getInterface" => Some(self.script_this_get_interface(env, rc, vals)),
            _ => None,
        }
    }

    /// `bsh.This#eval`：在当前会话里执行代码，共享顶层变量与函数。
    fn eval_source(&mut self, env: &mut JNIEnv, vals: &[Value]) -> Result<Value, String> {
        let src = match vals.first() {
            Some(v) => self.stringify(env, v).into_owned(),
            None => return Err("eval() requires one argument".to_string()),
        };
        self.run(env, &src)?;
        Ok(self.last_value.clone())
    }

    /// `bsh.This#getClassLoader`：优先用宿主注入的 `classLoader`，
    /// 没有注入时退到当前线程的上下文 ClassLoader。
    fn script_this_class_loader(&mut self, env: &mut JNIEnv) -> Result<Value, String> {
        if let Some(v @ Value::Obj(_)) = self.lookup_opt("classLoader") {
            return Ok(v);
        }
        let thread = java::call_static(env, "java.lang.Thread", "currentThread", &[])?;
        java::invoke(env, &thread, "getContextClassLoader", &[])
    }

    /// `bsh.This#getNameSpace`：把顶层变量做成 `java.util.HashMap` 快照返回。
    fn script_this_name_space(&mut self, env: &mut JNIEnv) -> Result<Value, String> {
        let map = java::new_instance(env, "java.util.HashMap", &[])?;
        let entries: Vec<(Rc<str>, Value)> = self
            .scopes
            .first()
            .map(|s| {
                s.borrow()
                    .entries()
                    .map(|(k, v)| (Rc::<str>::from(k), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (k, v) in entries {
            java::invoke(env, &map, "put", &[Value::Str(k), v])?;
        }
        Ok(map)
    }

    /// `bsh.This#invokeMethod`：按名字调用顶层函数，或直接调用方法引用 / lambda。
    /// 实参形式与 bsh 一致：`invokeMethod(name, new Object[]{...})`。
    fn script_this_invoke_method(
        &mut self,
        env: &mut JNIEnv,
        vals: &[Value],
    ) -> Result<Value, String> {
        let argv = match vals.get(1) {
            Some(Value::Array(items)) => items.borrow().clone(),
            None => Vec::new(),
            Some(_) => return Err("the second argument of invokeMethod must be an Object[]".to_string()),
        };
        match vals.first() {
            Some(Value::Str(name)) => self.call_function(env, name, &argv),
            Some(v) => self.call_value(env, v, &argv),
            None => Err("invokeMethod requires a method name or a method reference".to_string()),
        }
    }

    /// `bsh.This#getInterface`：把脚本对象包装成指定 Java 接口的代理。
    /// 传 `Class[]` 时按 bsh 返回 `Object[]`，每个接口各一个代理。
    fn script_this_get_interface(
        &mut self,
        env: &mut JNIEnv,
        rc: &Rc<RefCell<ScriptInstance>>,
        vals: &[Value],
    ) -> Result<Value, String> {
        let arg = match vals.first() {
            Some(v) => v,
            None => return Err("getInterface requires a Class argument".to_string()),
        };
        if let Value::Array(items) = arg {
            let list = items.borrow().clone();
            let mut out = Vec::with_capacity(list.len());
            for v in &list {
                out.push(self.script_proxy_value(env, rc, v)?);
            }
            return Ok(Value::Array(ArrayVal::new(out)));
        }
        self.script_proxy_value(env, rc, arg)
    }

    /// 单个接口实参转代理。
    ///
    /// 传入真实 `Class` 对象时直接用它建代理：类名会丢掉 Class 自带的 ClassLoader，
    /// 插件 dex / DexClassLoader 加载的接口随后按名字再解析一次必然失败
    /// （报「找不到类」）。只有 `Class` 字面量（`Value::ClassRef`）才退化成按名解析。
    fn script_proxy_value(
        &mut self,
        env: &mut JNIEnv,
        rc: &Rc<RefCell<ScriptInstance>>,
        v: &Value,
    ) -> Result<Value, String> {
        if let Value::Obj(_) = v {
            if java::is_instance(env, v, "java.lang.Class") {
                let class_obj = java::to_java(env, v)?;
                let id = java::register_script_obj(rc);
                let proxy = java::script_proxy_for_class(env, id, &class_obj)?;
                return Ok(Value::Obj(java::ObjRef::from_local(env, &proxy)?));
            }
        }
        let class = self.class_name_of(env, v)?;
        self.script_proxy_for(env, rc, &class)
    }

    /// 取 `Value` 表示的 Java 类型名；脚本类没有真实 Class，直接给出明确错误。
    fn class_name_of(&mut self, env: &mut JNIEnv, v: &Value) -> Result<String, String> {
        match v {
            Value::ClassRef(n) => {
                if self.script_class_name(n).is_some() {
                    Err(format!("script class {n} has no real Class; cannot create an interface proxy"))
                } else {
                    Ok(self.resolve_class_name(env, n))
                }
            }
            Value::Obj(_) => match java::invoke(env, v, "getName", &[])? {
                Value::Str(s) => Ok(s.to_string()),
                _ => Err("getInterface requires a Class argument".to_string()),
            },
            _ => Err("getInterface requires a Class argument".to_string()),
        }
    }

    /// 把脚本对象登记成 Java 侧代理（与传入 Java 接口参数时的代理同一套机制）。
    fn script_proxy_for(
        &self,
        env: &mut JNIEnv,
        rc: &Rc<RefCell<ScriptInstance>>,
        class: &str,
    ) -> Result<Value, String> {
        let id = java::register_script_obj(rc);
        let proxy = java::script_proxy(env, id, class)?;
        Ok(Value::Obj(java::ObjRef::from_local(env, &proxy)?))
    }

    /// 写入顶层脚本变量；变量已声明时按声明类型收口。
    fn global_set(&mut self, name: &str, v: Value) -> Value {
        if let Some(mut s) = self.scopes.first_mut().map(|s| s.borrow_mut()) {
            if let Some(v) = s.assign(name, v.clone()) {
                return v;
            }
            s.insert(name.to_string(), v.clone());
        }
        v
    }

    fn exec_stmt(&mut self, env: &mut JNIEnv, stmt: &Stmt) -> Rt {
        match stmt {
            Stmt::Expr(e) => {
                let v = self.eval(env, e)?;
                self.last_value = v;
                Ok(Flow::Normal)
            }
            Stmt::Decl(items) => {
                for item in items {
                    let v = match &item.init {
                        // 三目两个分支会做数值提升（`flag ? 1 : 2.0` 得 double），
                        // 与 Java 一样按声明类型收口，否则 int 变量里会留下浮点值。
                        Some(Expr::Ternary(..)) => narrow_numeric(&item.ty, self.eval(env, item.init.as_ref().unwrap())?),
                        Some(e) => self.eval(env, e)?,
                        // 未初始化的基本类型变量按声明类型取默认值（与字段一致），
                        // 而不是 null：null 参与算术只会得到一条含义不明的报错。
                        None => field_default(&item.ty),
                    };
                    self.declare_last_typed(env, &item.name, &item.ty, v)?;
                }
                Ok(Flow::Normal)
            }
            Stmt::Block(b) => self.exec_block(env, b),
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                if self.eval(env, cond)?.truthy() {
                    self.exec_stmt(env, then_branch)
                } else if let Some(e) = else_branch {
                    self.exec_stmt(env, e)
                } else {
                    Ok(Flow::Normal)
                }
            }
            Stmt::While { cond, body } => self.exec_while(env, cond, body, None),
            Stmt::DoWhile { body, cond } => self.exec_do_while(env, body, cond, None),
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                self.scopes.push(new_scope());
                let r = self.exec_for(env, init, cond, update, body, None);
                self.pop_scope(env);
                r
            }
            Stmt::ForEach {
                ty,
                name,
                iter,
                body,
            } => self.exec_for_each(env, ty.as_ref(), name, iter, body, None),
            Stmt::Return(e) => {
                let v = match e {
                    Some(x) => self.eval(env, x)?,
                    None => Value::Null,
                };
                Ok(Flow::Return(v))
            }
            Stmt::Break(l) => Ok(Flow::Break(l.clone())),
            Stmt::Continue(l) => Ok(Flow::Continue(l.clone())),
            Stmt::Yield(e) => {
                let v = match e {
                    Some(x) => self.eval(env, x)?,
                    None => Value::Null,
                };
                Ok(Flow::Yield(v))
            }
            Stmt::Try {
                resources,
                body,
                catches,
                finally,
            } => self.exec_try(env, resources, body, catches, finally),
            Stmt::Throw(e) => {
                let v = self.eval(env, e)?;
                // 保留异常对象，让 catch 绑定真实 Throwable。
                java::keep_throwable(env, &v);
                Err(self.stringify(env, &v).into_owned())
            }
            Stmt::Assert { cond, message } => {
                let ok = self.eval(env, cond)?.truthy();
                if ok {
                    return Ok(Flow::Normal);
                }
                // message 只在断言失败时求值（Java 语义）。
                let msg = match message {
                    Some(e) => {
                        let v = self.eval(env, e)?;
                        let s = self.stringify(env, &v);
                        format!("java.lang.AssertionError: {s}")
                    }
                    None => "java.lang.AssertionError".to_string(),
                };
                Err(msg)
            }
            Stmt::Switch { subject, sections } => self.exec_switch(env, subject, sections, None),
            Stmt::Func(f) => {
                self.define_func(f);
                Ok(Flow::Normal)
            }
            Stmt::Import { name, is_static } => {
                self.do_import(name, *is_static);
                Ok(Flow::Normal)
            }
            Stmt::Package(name) => {
                // 预处理阶段已生效；这里兜底（例如交互式分片执行）。
                if self.package.is_none() {
                    self.package = Some(name.clone());
                }
                Ok(Flow::Normal)
            }
            Stmt::Class(def) => {
                self.define_class(env, def)?;
                Ok(Flow::Normal)
            }
            Stmt::Labeled { label, body } => match body.as_ref() {
                Stmt::While { cond, body } => self.exec_while(env, cond, body, Some(label)),
                Stmt::DoWhile { body, cond } => {
                    self.exec_do_while(env, body, cond, Some(label))
                }
                Stmt::For {
                    init,
                    cond,
                    update,
                    body,
                } => {
                    self.scopes.push(new_scope());
                    let r = self.exec_for(env, init, cond, update, body, Some(label));
                    self.pop_scope(env);
                    r
                }
                Stmt::ForEach {
                    ty,
                    name,
                    iter,
                    body,
                } => self.exec_for_each(env, ty.as_ref(), name, iter, body, Some(label)),
                Stmt::Switch { subject, sections } => {
                    self.exec_switch(env, subject, sections, Some(label))
                }
                other => match self.exec_stmt(env, other)? {
                    Flow::Break(Some(l)) if l == *label => Ok(Flow::Normal),
                    Flow::Break(None) => Ok(Flow::Normal),
                    f => Ok(f),
                },
            },
            Stmt::Synchronized { lock, body } => self.exec_synchronized(env, lock, body),
        }
    }

    /// `synchronized (lock) { ... }`：对真实 Java 对象进入 JVM 监视器，
    /// 与其他 Java 线程互斥；块内任何出口（正常结束、break/return、异常）都会释放。
    fn exec_synchronized(&mut self, env: &mut JNIEnv, lock: &Expr, body: &Stmt) -> Rt {
        let v = self.eval(env, lock)?;
        match &v {
            // Java 的 synchronized 不接受 null，也不接受基本类型。
            Value::Null => return Err("java.lang.NullPointerException".to_string()),
            Value::Bool(_) | Value::Int(_) | Value::Byte(_) | Value::Short(_) | Value::Long(_) | Value::Float(_)
            | Value::Float32(_) | Value::Char(_) => {
                let s = self.stringify(env, &v);
                return Err(format!(
                    "unexpected type: {s} cannot be used as a monitor (synchronized requires a reference)"
                ));
            }
            _ => {}
        }
        let monitor = java::lock_monitor(env, &v)?;
        let g = match monitor {
            Some(g) => g,
            // 没有 Java 侧身份的值（字符串、脚本对象）：跨桥每次都会新建对象，
            // 拿新对象当锁没有意义，因此不进入 JVM 监视器。
            //
            // 互斥只靠会话闸门：同一个 BshEngine 内成立；两个引擎之间不成立，
            // 但脚本对象本来就不能跨会话共享（id 只在会话内唯一）。
            // 两个必须知道的缺口：
            // - 块内调用 ui() / Thread.sleep 等会让出闸门，这期间别的线程能进入同一会话，
            //   互斥短暂失效；
            // - 脚本对象交给 Java 后是新建的 ScriptHandle（或接口代理），Java 侧
            //   synchronized (handle) 锁的是那个代理对象，与这里的脚本对象不是同一把锁，
            //   两边根本不互斥。需要跨语言互斥时把 Java 的锁对象注入脚本，两边锁同一个对象。
            None => return self.exec_stmt(env, body),
        };
        let obj = unsafe { JObject::from_raw(g.as_obj().as_raw()) };
        java::enter_monitor(env, &obj)?;
        let r = self.exec_stmt(env, body);
        // 退出监视器不能静默失败：MonitorExit 失败时别的线程再也拿不到这把锁，
        // 必须把错误报出去（块内已有错误时以原错误为主，另注明退出也失败）。
        match (r, java::monitor(env, &obj, false)) {
            (Ok(flow), Ok(())) => Ok(flow),
            (Ok(_), Err(msg)) => Err(format!(
                "synchronized block finished but {msg}; monitor left locked for other threads"
            )),
            (Err(e), Ok(())) => Err(e),
            (Err(e), Err(msg)) => Err(format!("{e} ({msg}; monitor left locked for other threads)")),
        }
    }

    fn do_import(&mut self, name: &str, is_static: bool) {
        // 导入会改变简单名的解析结果，缓存整体失效。
        self.resolved_names.clear();
        self.shadowed_names.clear();
        self.class_exists.clear();
        if !is_static {
            if let Some(pkg) = name.strip_suffix(".*") {
                // 绝对包 + 相对包（`package a.b;` 里写 `import util.*;`）
                let mut pkgs = vec![pkg.to_string()];
                if let Some(cur) = &self.package {
                    if !pkg.starts_with(&format!("{cur}.")) {
                        pkgs.push(format!("{cur}.{pkg}"));
                    }
                }
                for p in pkgs {
                    if !self.wildcards.iter().any(|w| w == &p) {
                        self.wildcards.push(p);
                    }
                }
            } else {
                let simple = name.rsplit('.').next().unwrap_or(name);
                let full = self.relative_import(name);
                self.imports.insert(simple.to_string(), full);
            }
            return;
        }
        if let Some(cls) = name.strip_suffix(".*") {
            self.static_imports.push((cls.to_string(), None));
        } else {
            let mut parts: Vec<&str> = name.rsplitn(2, '.').collect();
            parts.reverse();
            let (cls, member) = if parts.len() == 2 {
                (parts[0].to_string(), Some(parts[1].to_string()))
            } else {
                (name.to_string(), None)
            };
            self.static_imports.push((cls, member));
        }
    }

    /// 导入名按「先绝对、后相对当前包」解释。
    ///
    /// 判据是磁盘上有没有对应文件：`package a.b;` 里 `import util.Helper;`
    /// 在 `<root>/util/Helper.java` 不存在、而 `<root>/a/b/util/Helper.java` 存在时，
    /// 才把导入名补全为 `a.b.util.Helper`。
    fn relative_import(&self, name: &str) -> String {
        let cur = match &self.package {
            Some(c) => c,
            None => return name.to_string(),
        };
        let root = match &self.script_root {
            Some(r) => r,
            None => return name.to_string(),
        };
        if package_path(root, name).is_file() {
            return name.to_string();
        }
        let rel = format!("{cur}.{name}");
        if package_path(root, &rel).is_file() {
            return rel;
        }
        name.to_string()
    }

    fn exec_while(
        &mut self,
        env: &mut JNIEnv,
        cond: &Expr,
        body: &Stmt,
        label: Option<&str>,
    ) -> Rt {
        loop {
            // 循环体是单条语句时不经过 exec_list 的检查点，每轮必须自己看一眼：
            // 会话在阻塞调用期间被销毁后，帧已被丢弃，不能再在空帧上继续跑。
            if self.is_closed() {
                return Err("interpreter session closed".to_string());
            }
            if !self.eval(env, cond)?.truthy() {
                break;
            }
            match classify(self.exec_stmt(env, body)?, label) {
                LoopAction::Next => {}
                LoopAction::Break => return Ok(Flow::Normal),
                LoopAction::Return(v) => return Ok(Flow::Return(v)),
                LoopAction::Propagate(f) => return Ok(f),
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_do_while(
        &mut self,
        env: &mut JNIEnv,
        body: &Stmt,
        cond: &Expr,
        label: Option<&str>,
    ) -> Rt {
        loop {
            if self.is_closed() {
                return Err("interpreter session closed".to_string());
            }
            match classify(self.exec_stmt(env, body)?, label) {
                LoopAction::Next => {}
                LoopAction::Break => return Ok(Flow::Normal),
                LoopAction::Return(v) => return Ok(Flow::Return(v)),
                LoopAction::Propagate(f) => return Ok(f),
            }
            if !self.eval(env, cond)?.truthy() {
                break;
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_for(
        &mut self,
        env: &mut JNIEnv,
        init: &Option<Box<Stmt>>,
        cond: &Option<Expr>,
        update: &[Expr],
        body: &Stmt,
        label: Option<&str>,
    ) -> Rt {
        if let Some(i) = init {
            match self.exec_stmt(env, i)? {
                Flow::Normal => {}
                other => return Ok(other),
            }
        }
        // Java 的经典 for：循环变量是整个循环共用的一个变量，体内赋值跨轮持久。
        // 闭包「捕获当轮值」的语义由 loop_snaps 登记 + 捕获时快照实现，
        // 不再每轮复制作用域帧（旧实现的体内赋值会写进每轮副本被丢弃，违反 Java 语义）。
        let per_iter: Vec<String> = match init {
            Some(s) => match &**s {
                Stmt::Decl(items) => items.iter().map(|i| i.name.clone()).collect(),
                _ => Vec::new(),
            },
            None => Vec::new(),
        };
        let snap_base = self.loop_snaps.len();
        if !per_iter.is_empty() {
            // Stmt::For 进入时已为本语句压了一个帧，init 的声明都落在里面。
            if let Some(frame) = self.scopes.last().cloned() {
                for name in &per_iter {
                    self.loop_snaps.push(LoopSnap::Named {
                        name: Rc::from(name.as_str()),
                        src: frame.clone(),
                    });
                }
            }
        }
        let res: Rt = 'for_loop: loop {
            if self.is_closed() {
                break Err("interpreter session closed".to_string());
            }
            if let Some(c) = cond {
                let cv = match self.eval(env, c) {
                    Ok(v) => v,
                    Err(e) => break 'for_loop Err(e),
                };
                if !cv.truthy() {
                    break Ok(Flow::Normal);
                }
            }
            let flow = match self.exec_stmt(env, body) {
                Ok(f) => f,
                Err(e) => break 'for_loop Err(e),
            };
            match classify(flow, label) {
                LoopAction::Next => {}
                LoopAction::Break => break Ok(Flow::Normal),
                LoopAction::Return(v) => break Ok(Flow::Return(v)),
                LoopAction::Propagate(f) => break Ok(f),
            }
            for u in update {
                if let Err(e) = self.eval(env, u) {
                    break 'for_loop Err(e);
                }
            }
        };
        self.loop_snaps.truncate(snap_base);
        res
    }

    fn exec_for_each(
        &mut self,
        env: &mut JNIEnv,
        ty: Option<&TypeRef>,
        name: &str,
        iter: &Expr,
        body: &Stmt,
        label: Option<&str>,
    ) -> Rt {
        let it = self.eval(env, iter)?;
        // 数组和脚本对象本来就在 Rust 侧按需取值；Java 对象先尝试惰性迭代器，
        // 不行（数组等）再退回全量物化。无限 / 惰性序列只有前一种不会 OOM。
        if let Value::Obj(_) = &it {
            match java::make_iter(env, &it)? {
                Some(handle) => return self.exec_for_each_iter(env, ty, name, handle, body, label),
                None => {
                    let items = java::iterate(env, &it)?;
                    return self.run_for_each_items(env, ty, name, items, body, label);
                }
            }
        }
        let items: Vec<Value> = match &it {
            Value::Array(a) => a.borrow().clone(),
            Value::Str(_) => {
                return Err(
                    "for-each not applicable to expression type: java.lang.String, \
                     required array or java.lang.Iterable"
                        .to_string(),
                );
            }
            Value::Null => {
                return Err("java.lang.NullPointerException: cannot iterate over null".to_string());
            }
            Value::ScriptObj(_) => self.iterate_script(env, &it)?,
            other => java::iterate(env, other)?,
        };
        self.run_for_each_items(env, ty, name, items, body, label)
    }

    fn run_for_each_items(
        &mut self,
        env: &mut JNIEnv,
        ty: Option<&TypeRef>,
        name: &str,
        items: Vec<Value>,
        body: &Stmt,
        label: Option<&str>,
    ) -> Rt {
        // 元素变量是每轮一份的语义（Java 的 for-each 变量每轮独立），但整个循环
        // 复用同一个专用帧，每轮只覆盖值：省掉每轮 new_scope 分配和 pop_scope 的
        // 代理扫描。闭包捕获当轮元素值由 loop_snaps 登记 + 捕获时整帧快照实现。
        let frame = new_scope();
        self.scopes.push(frame.clone());
        let snap_base = self.loop_snaps.len();
        self.loop_snaps.push(LoopSnap::Frame(frame.clone()));
        let res: Rt = (|| {
            for item in items {
                match ty {
                    Some(t) => {
                        self.declare_last_typed(env, name, t, item)?;
                    }
                    None => self.declare_last(name, item),
                }
                let flow = self.exec_stmt(env, body)?;
                match classify(flow, label) {
                    LoopAction::Next => {}
                    LoopAction::Break => return Ok(Flow::Normal),
                    LoopAction::Return(v) => return Ok(Flow::Return(v)),
                    LoopAction::Propagate(f) => return Ok(f),
                }
            }
            Ok(Flow::Normal)
        })();
        self.loop_snaps.truncate(snap_base);
        self.pop_scope(env);
        res
    }

    /// 按 Java `Iterator` 逐个取元素执行 for-each 循环体（`handle` 是迭代器的全局引用）。
    fn exec_for_each_iter(
        &mut self,
        env: &mut JNIEnv,
        ty: Option<&TypeRef>,
        name: &str,
        handle: Value,
        body: &Stmt,
        label: Option<&str>,
    ) -> Rt {
        // 与 run_for_each_items 相同的复用帧方案，见那里的说明。
        let frame = new_scope();
        self.scopes.push(frame.clone());
        let snap_base = self.loop_snaps.len();
        self.loop_snaps.push(LoopSnap::Frame(frame.clone()));
        let res: Rt = 'fe_loop: loop {
            // 宿主在阻塞调用期间销毁了会话：停止迭代。
            if self.is_closed() {
                break Err("interpreter session closed".to_string());
            }
            let item = match java::iter_next(env, &handle) {
                Ok(Some(v)) => v,
                Ok(None) => break Ok(Flow::Normal),
                Err(e) => break 'fe_loop Err(e),
            };
            match ty {
                Some(t) => {
                    if let Err(e) = self.declare_last_typed(env, name, t, item) {
                        break 'fe_loop Err(e);
                    }
                }
                None => self.declare_last(name, item),
            }
            let flow = match self.exec_stmt(env, body) {
                Ok(f) => f,
                Err(e) => break 'fe_loop Err(e),
            };
            match classify(flow, label) {
                LoopAction::Next => {}
                LoopAction::Break => break Ok(Flow::Normal),
                LoopAction::Propagate(f) => break Ok(f),
                LoopAction::Return(v) => break Ok(Flow::Return(v)),
            }
        };
        self.loop_snaps.truncate(snap_base);
        self.pop_scope(env);
        res
    }

    /// 遍历脚本对象：要求脚本类实现 Iterable（iterator/hasNext/next）。
    fn iterate_script(&mut self, env: &mut JNIEnv, v: &Value) -> Result<Vec<Value>, String> {
        let it = self.invoke_value_method(env, v, "iterator", &[])?;
        let mut out = Vec::new();
        loop {
            let more = self.invoke_value_method(env, &it, "hasNext", &[])?;
            if !matches!(more, Value::Bool(true)) {
                break;
            }
            out.push(self.invoke_value_method(env, &it, "next", &[])?);
        }
        Ok(out)
    }

    fn exec_try(
        &mut self,
        env: &mut JNIEnv,
        resources: &[Resource],
        body: &Stmt,
        catches: &[Catch],
        finally: &Option<Box<Stmt>>,
    ) -> Rt {
        // 新的 try 是新的异常上下文，先清掉外层遗留的异常对象。
        java::clear_throwable();
        self.scopes.push(new_scope());
        let mut declared: Vec<Value> = Vec::new();
        let mut result: Rt = Ok(Flow::Normal);
        for r in resources {
            match self.eval(env, &r.init) {
                Ok(v) => {
                    self.declare_last(&r.name, v.clone());
                    declared.push(v);
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if result.is_ok() {
            result = self.exec_stmt(env, body);
        }
        // 失败时先取出主异常实体：close 抛出的异常按 Java 规则压制（addSuppressed）到它上面，
        // 既不能覆盖主异常，也不能像以前那样被直接丢掉。
        let mut primary: Option<GlobalRef> = if result.is_err() {
            java::take_throwable()
        } else {
            None
        };
        let mut primary_msg: Option<String> = match &result {
            Err(e) => Some(e.clone()),
            Ok(_) => None,
        };
        // body / 资源初始化是否已经失败。失败时 close 异常只能被压制或丢弃，
        // 绝不能再变成新的主异常。
        let body_failed = result.is_err();
        // 逆序关闭资源：所有已声明的资源都要关，某个 close 失败不影响后面继续关。
        for v in declared.iter().rev() {
            let Err(e) = self.invoke_value_method(env, v, "close", &[]) else {
                continue;
            };
            // close 抛出的异常实体：Java 异常留在 LAST_THROWABLE 里，脚本错误按消息合成。
            let exc = java::take_throwable().or_else(|| match synth_throwable(env, &e) {
                Some(Value::Obj(g)) => g.to_global(env).ok(),
                _ => None,
            });
            match primary {
                Some(ref p) => {
                    if let Some(x) = exc {
                        java::add_suppressed(env, p, &x);
                    }
                }
                None => {
                    // 只有 body 正常时才由第一个 close 异常接手；body 已失败时
                    // 没有主异常对象可挂（脚本 `throw "x"` 不产生 Throwable），
                    // 把 close 错误拼进消息，否则整条错误会就此消失。
                    if !body_failed && primary_msg.is_none() {
                        primary = exc;
                        primary_msg = Some(e);
                    } else if let Some(m) = primary_msg.as_mut() {
                        m.push_str("; suppressed: ");
                        m.push_str(&e);
                    } else {
                        primary_msg = Some(e);
                    }
                }
            }
        }
        // 主异常消息是唯一出口：body 失败时也要用拼接后的消息覆盖 `result`，
        // 否则上面拼进 primary_msg 的 close 错误到不了 catch / 调用方。
        if let Some(e) = primary_msg {
            result = Err(e);
        }
        // 恢复主异常对象，供 catch 绑定。
        match primary {
            Some(g) => java::put_throwable(g),
            None => java::clear_throwable(),
        }
        if let Err(msg) = &result {
            let msg = msg.clone();
            // 优先绑定真实的挂起异常对象，缺失时按消息合成一个。
            let exc = match java::take_throwable() {
                Some(g) => Value::Obj(g.into()),
                None => synth_throwable(env, &msg).unwrap_or_else(|| Value::Str(msg.clone().into())),
            };
            let mut matched = false;
            for c in catches {
                if catch_matches(env, &c.types, &exc, &msg) {
                    matched = true;
                    self.scopes.push(new_scope());
                    if !c.var.is_empty() {
                        self.declare_last(&c.var, exc.clone());
                    }
                    let r = self.exec_list(env, &c.body);
                    self.pop_scope(env);
                    result = r;
                    break;
                }
            }
            if !matched {
                // 没有 catch 命中：异常实体原样放回，外层 try / 调用方拿到的仍是原始对象。
                // 否则外层只能按消息重建，自定义异常没有 `(String)` 构造器时会退化成
                // 别的类型，`catch (IOException e)` 就此匹配不上。
                match &exc {
                    // 异常实体要放回 LAST_THROWABLE 跨调用保留，取全局引用。
                    Value::Obj(g) => match g.to_global(env) {
                        Ok(g) => java::put_throwable(g),
                        Err(_) => java::clear_throwable(),
                    },
                    _ => java::clear_throwable(),
                }
            }
        }
        if let Some(f) = finally {
            let fr = self.exec_stmt(env, f);
            match fr {
                Ok(Flow::Normal) => {}
                other => {
                    self.pop_scope(env);
                    return other;
                }
            }
        }
        self.pop_scope(env);
        result
    }

    fn exec_switch(
        &mut self,
        env: &mut JNIEnv,
        subject: &Expr,
        sections: &[SwitchSection],
        label: Option<&str>,
    ) -> Rt {
        let subj = self.eval(env, subject)?;
        let (start, default_idx, bindings) = self.match_switch(env, &subj, sections)?;
        let mut i = match start.or(default_idx) {
            Some(i) => i,
            None => return Ok(Flow::Normal),
        };
        self.scopes.push(Rc::new(RefCell::new(bindings)));
        let mut result = Ok(Flow::Normal);
        while i < sections.len() {
            let (body, arrow) = match &sections[i] {
                SwitchSection::Case { body, arrow, .. } => (body, *arrow),
                SwitchSection::Default { body, arrow } => (body, *arrow),
            };
            match self.exec_list(env, body) {
                Err(e) => {
                    result = Err(e);
                    break;
                }
                Ok(Flow::Normal) => {
                    // 箭头段不穿透；冒号段继续向下执行
                    if arrow {
                        break;
                    }
                }
                Ok(Flow::Break(None)) => break,
                Ok(Flow::Break(Some(l))) if Some(l.as_str()) == label => break,
                Ok(Flow::Yield(_)) => {
                    // `yield` 只能给 switch 表达式供值；switch 语句里拿到它说明写法非法，
                    // 继续向上传播会被 run_file 等只检查 Err 的调用点静默丢弃。
                    result = Err("yield only allowed in a switch expression".to_string());
                    break;
                }
                Ok(other) => {
                    result = Ok(other);
                    break;
                }
            }
            i += 1;
        }
        self.pop_scope(env);
        result
    }

    /// 找出 switch 的起始段、default 段下标以及模式绑定。
    fn match_switch(
        &mut self,
        env: &mut JNIEnv,
        subj: &Value,
        sections: &[SwitchSection],
    ) -> Result<(Option<usize>, Option<usize>, ScopeMap), String> {
        let mut default_idx: Option<usize> = None;
        for (i, sec) in sections.iter().enumerate() {
            match sec {
                SwitchSection::Case { labels, guard, .. } => {
                    for l in labels {
                        let mut bindings = ScopeMap::default();
                        let matched = match l {
                            SwitchLabel::Expr(e) => {
                                // 枚举 switch 允许省略类名：`case RED:`。
                                // 变量解析不到时，回退到 subject 所属脚本类的静态常量。
                                let lv = if let (Expr::Var(n), Value::ScriptObj(rc)) = (e, subj) {
                                    if self.lookup_opt(n).is_some() {
                                        self.eval(env, e)?
                                    } else {
                                        let cls = rc.borrow().class.clone();
                                        match self.get_static(&cls, n) {
                                            Some(v) => v,
                                            None => self.eval(env, e)?,
                                        }
                                    }
                                } else {
                                    self.eval(env, e)?
                                };
                                eq_values(&mut *env, subj, &lv)
                            }
                            SwitchLabel::Null => matches!(subj, Value::Null),
                            SwitchLabel::NullDefault => {
                                // null 时匹配本段；其余值作为 default 兜底。
                                if matches!(subj, Value::Null) {
                                    true
                                } else {
                                    if default_idx.is_none() {
                                        default_idx = Some(i);
                                    }
                                    false
                                }
                            }
                            SwitchLabel::Pattern(p) => {
                                self.match_pattern(env, subj, p, &mut bindings)?
                            }
                        };
                        if !matched {
                            continue;
                        }
                        if let Some(g) = guard {
                            if !self.guard_ok(env, g, &bindings)? {
                                continue;
                            }
                        }
                        return Ok((Some(i), default_idx, bindings));
                    }
                }
                SwitchSection::Default { .. } => default_idx = Some(i),
            }
        }
        Ok((None, default_idx, ScopeMap::default()))
    }

    /// 在绑定的临时作用域中求值 `when` 守卫。
    fn guard_ok(
        &mut self,
        env: &mut JNIEnv,
        guard: &Expr,
        bindings: &ScopeMap,
    ) -> Result<bool, String> {
        self.scopes.push(Rc::new(RefCell::new(bindings.clone())));
        let r = self.eval(env, guard);
        self.pop_scope(env);
        Ok(r?.truthy())
    }

    /// 尝试用模式匹配一个值，成功时填充绑定。
    fn match_pattern(
        &mut self,
        env: &mut JNIEnv,
        v: &Value,
        p: &Pattern,
        out: &mut ScopeMap,
    ) -> Result<bool, String> {
        match p {
            Pattern::Type {
                type_name,
                binding,
            } => {
                if !self.pattern_type_matches(env, v, type_name) {
                    return Ok(false);
                }
                if let Some(name) = binding {
                    out.insert(name.clone(), v.clone());
                }
                Ok(true)
            }
            Pattern::Record {
                type_name,
                components,
            } => {
                let (cls, fields) = match v {
                    Value::ScriptObj(rc) => {
                        let b = rc.borrow();
                        (b.class.clone(), b.fields.clone())
                    }
                    _ => return Ok(false),
                };
                if !self.class_name_matches(&cls, type_name) || !self.class_is_record(&cls) {
                    return Ok(false);
                }
                let names = self.record_components(&cls);
                if names.len() != components.len() {
                    return Ok(false);
                }
                for (name, cp) in names.iter().zip(components.iter()) {
                    let fv = fields.get(name).cloned().unwrap_or(Value::Null);
                    if !self.match_pattern(env, &fv, cp, out)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    fn pattern_type_matches(&mut self, env: &mut JNIEnv, v: &Value, ty: &str) -> bool {
        let simple = ty.rsplit('.').next().unwrap_or(ty);
        // record 组件里的 `var` 只要求非 null
        if simple == "var" {
            return !matches!(v, Value::Null);
        }
        self.instance_of(env, v, ty)
    }

    fn class_name_matches(&self, class: &str, ty: &str) -> bool {
        class == ty || ty.rsplit('.').next() == Some(class)
    }

    /// switch 表达式求值（Java 14 / 21 模式匹配）。
    fn eval_switch_expr(
        &mut self,
        env: &mut JNIEnv,
        subject: &Expr,
        sections: &[SwitchSection],
    ) -> Result<Value, String> {
        let subj = self.eval(env, subject)?;
        let (start, default_idx, bindings) = self.match_switch(env, &subj, sections)?;
        let start = match start.or(default_idx) {
            Some(i) => i,
            None => return Err("the switch expression has no matching branch".to_string()),
        };
        self.scopes.push(Rc::new(RefCell::new(bindings)));
        let result = self.eval_switch_sections(env, sections, start);
        self.pop_scope(env);
        result
    }

    fn eval_switch_sections(
        &mut self,
        env: &mut JNIEnv,
        sections: &[SwitchSection],
        mut i: usize,
    ) -> Result<Value, String> {
        loop {
            if i >= sections.len() {
                return Err("the switch expression is missing a yield".to_string());
            }
            let (body, arrow) = match &sections[i] {
                SwitchSection::Case { body, arrow, .. } => (body, *arrow),
                SwitchSection::Default { body, arrow } => (body, *arrow),
            };
            // 箭头段 `case X -> expr;` 直接产出表达式值
            if arrow && body.len() == 1 {
                if let Stmt::Expr(e) = &body[0] {
                    return self.eval(env, e);
                }
            }
            match self.exec_list(env, body)? {
                Flow::Yield(v) => return Ok(v),
                Flow::Normal => i += 1,
                Flow::Break(_) | Flow::Continue(_) | Flow::Return(_) => {
                    return Err("break/continue/return not allowed in a switch expression".to_string())
                }
            }
        }
    }

    // ------------------------------------------------------------ 变量

    /// 回查外层脚本作用域时的下界。
    ///
    /// `scopes[0]` 固定是脚本顶层作用域，任何一帧都可以读写它。`global_floor`
    /// 只在 eval 进行中有效，eval 结束后会还原成进入前的值（通常是 0）；
    /// 直接拿它当下界，加载之后由 Java 触发的回调（钩子、监听器）就读不到
    /// 顶层变量，报 Undefined variable。所以下界至少是 1。
    fn outer_floor(&self, floor: usize) -> usize {
        floor.min(self.global_floor.max(1))
    }

    fn lookup_opt(&self, name: &str) -> Option<Value> {
        let floor = self
            .scope_floors
            .last()
            .copied()
            .unwrap_or(0)
            .min(self.scopes.len());
        // 当前函数帧内的局部变量（参数、局部声明）优先。
        for scope in self.scopes[floor..].iter().rev() {
            if let Some(v) = scope.borrow().get(name) {
                return Some(v.clone());
            }
        }
        if name == "$_" {
            return Some(self.last_value.clone());
        }
        if let Some(Value::ScriptObj(rc)) = self.this_stack.last() {
            let rc = rc.clone();
            // 沿 `__outer` 链查找：成员内部类可以直接访问外围实例的字段。
            let mut cur = Some(rc);
            while let Some(rc) = cur {
                let b = rc.borrow();
                if let Some(v) = b.fields.get(name) {
                    return Some(v.clone());
                }
                cur = match b.fields.get("__outer") {
                    Some(Value::ScriptObj(o)) => Some(o.clone()),
                    _ => None,
                };
            }
        }
        // 实例字段优先于外层脚本作用域里的同名变量（Java 语义），
        // 否则方法里 `x = v` 会写到全局变量而字段始终是 null。
        // 只回查到脚本顶层为止（global_floor）：更内层的作用域属于调用方的
        // 函数帧，被调函数沿链读到它们就等于读到了调用方的局部变量。
        let outer = self.outer_floor(floor);
        for scope in self.scopes[..outer].iter().rev() {
            if let Some(v) = scope.borrow().get(name) {
                return Some(v.clone());
            }
        }
        for cls in self.class_stack.iter().rev() {
            // 嵌套类可以按简单名访问外围类的静态成员。
            for c in enclosing_classes(cls) {
                if let Some(v) = self.get_static(&c, name) {
                    return Some(v);
                }
            }
        }
        None
    }

    fn try_static_import_field(&mut self, env: &mut JNIEnv, name: &str) -> Option<Value> {
        for (cls, member) in self.static_imports.iter() {
            let wanted = match member {
                Some(m) => m == name,
                None => true,
            };
            if !wanted {
                continue;
            }
            if let Ok(v) = java::get_static_field(env, cls, name) {
                return Some(v);
            }
        }
        None
    }

    fn lookup_var(&mut self, env: &mut JNIEnv, name: &str) -> Result<Value, String> {
        if let Some(v) = self.lookup_opt(name) {
            return Ok(v);
        }
        if let Some(key) = self.ensure_class(env, name)? {
            return Ok(Value::ClassRef(key));
        }
        if let Some(v) = self.try_static_import_field(env, name) {
            return Ok(v);
        }
        let full = self.resolve_class_name(env, name);
        if self.is_class(env, &full) {
            return Ok(Value::ClassRef(full));
        }
        Err(format!("Undefined variable: {name}"))
    }

    /// 带缓存的 `java::is_class`（结果含否定结果缓存在 `class_exists`）。
    fn is_class(&mut self, env: &mut JNIEnv, name: &str) -> bool {
        if let Some(v) = self.class_exists.get(name) {
            return *v;
        }
        let v = crate::java::is_class(env, name);
        self.class_exists.insert(name.to_string(), v);
        v
    }

    fn resolve_class_name(&mut self, env: &mut JNIEnv, name: &str) -> String {
        if let Some(full) = self.resolved_names.get(name) {
            return full.clone();
        }
        let full = self.resolve_class_name_uncached(env, name);
        self.resolved_names
            .insert(name.to_string(), full.clone());
        full
    }

    fn resolve_class_name_uncached(&mut self, env: &mut JNIEnv, name: &str) -> String {
        if let Some(full) = self.imports.get(name) {
            return full.clone();
        }
        if name.contains('.') {
            if let Some((head, rest)) = name.split_once('.') {
                // `AlertDialog.Builder`：首段是导入的简单类名时补全包名。
                if let Some(full) = self.imports.get(head) {
                    return format!("{full}.{rest}");
                }
                // `LinearLayout.LayoutParams`：首段是通配符导入包下的类时补全包名。
                for pkg in self.wildcards.clone() {
                    let cand = format!("{pkg}.{head}");
                    if self.is_class(env, &cand) {
                        let full = format!("{cand}.{rest}");
                        // 只有拼接结果确实是类（含 `Outer$Inner` 嵌套类）才采用。
                        if self.is_class(env, &full) {
                            return full;
                        }
                    }
                }
            }
            return name.to_string();
        }
        for pkg in self.wildcards.clone() {
            let cand = format!("{pkg}.{name}");
            if self.is_class(env, &cand) {
                return cand;
            }
        }
        name.to_string()
    }

    // ------------------------------------------------------------ 求值

    fn eval_args(&mut self, env: &mut JNIEnv, args: &[Expr]) -> Result<Vec<Value>, String> {
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            out.push(self.eval(env, a)?);
        }
        Ok(out)
    }

    /// 同一次方法调用中实参只求值一次：调用方在多个查找分支间复用时缓存结果。
    fn args_cached(
        &mut self,
        env: &mut JNIEnv,
        cache: &mut Option<Vec<Value>>,
        args: &[Expr],
    ) -> Result<Vec<Value>, String> {
        if let Some(v) = cache.as_ref() {
            return Ok(v.clone());
        }
        let v = self.eval_args(env, args)?;
        *cache = Some(v.clone());
        Ok(v)
    }

    fn eval(&mut self, env: &mut JNIEnv, e: &Expr) -> Result<Value, String> {
        match e {
            Expr::Int(i) => Ok(Value::Int(*i)),
            Expr::Long(i) => Ok(Value::Long(*i)),
            Expr::Float(f) => Ok(Value::Float(*f)),
            Expr::Float32(f) => Ok(Value::Float32(*f)),
            Expr::Str(s) => Ok(Value::Str(s.as_str().into())),
            Expr::Char(c) => Ok(Value::Char(*c)),
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Null => Ok(Value::Null),
            Expr::Var(name) => self.lookup_var(env, name),
            Expr::ArrayLit(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for it in items {
                    vals.push(self.eval(env, it)?);
                }
                Ok(Value::Array(ArrayVal::new(vals)))
            }
            Expr::Assign(target, value) => {
                // `x = x + e` 融合快路径：读改写一次完成（与 OpAssign 同一套机制）。
                // Java 求值顺序不变：先读左值 x，再求右值 e，最后写入。
                // cur 不是 Int/Long 或目标不在栈上帧时落回通用路径。
                if let Expr::Var(name) = &**target {
                    if let Expr::Binary(op, lhs, rhs) = &**value {
                        if let Expr::Var(lname) = &**lhs {
                            if lname == name {
                                if let Some((frame, cur, ty)) = self.var_slot_value(name) {
                                    if matches!(cur, Value::Int(_) | Value::Long(_)) {
                                        let rv = self.eval(env, rhs)?;
                                        let v = self.binary(env, *op, &cur, &rv)?;
                                        let v = match &ty {
                                            Some(t) => narrow_numeric(t, v),
                                            None => v,
                                        };
                                        frame.borrow_mut().set(name, v.clone());
                                        return Ok(v);
                                    }
                                }
                            }
                        }
                    }
                }
                // Java 求值顺序：左值的 base/下标/receiver 先完整求值，再求右值。
                // `a[i++] = i` 必须先取下标（i 的旧值）再求右边。
                let parts = self.pre_eval_lvalue(env, target)?;
                let v = self.eval(env, value)?;
                self.assign_with(env, target, v, parts)
            }
            Expr::OpAssign(op, target, value) => {
                // Var 目标的整数读改写快路径：一次帧查找拿到当前值与声明类型，
                // 省掉 read_lvalue 的完整求值与 var_declared_type 的第二次独立查找。
                // 算术复用 binary（语义不变）；声明类型收口复用 narrow_numeric，
                // 与通用路径先 narrow 再 coerce 的结果一致（Int/Long 场景 coerce
                // 是恒等，直接写槽位）。当前值不是 Int/Long 时落回通用路径，
                // 右值不在快路径里求值，无重复求值风险。
                if let Expr::Var(name) = &**target {
                    if let Some((frame, cur, ty)) = self.var_slot_value(name) {
                        if matches!(cur, Value::Int(_) | Value::Long(_)) {
                            let rhs = self.eval(env, value)?;
                            let v = self.binary(env, *op, &cur, &rhs)?;
                            let v = match &ty {
                                Some(t) => narrow_numeric(t, v),
                                None => v,
                            };
                            frame.borrow_mut().set(name, v.clone());
                            return Ok(v);
                        }
                    }
                }
                // `a[idx()] += v`：base 与下标只求值一次，读改写共用；
                // rhs 在读之后求值，与 Java 的复合赋值顺序一致。
                let parts = self.pre_eval_lvalue(env, target)?;
                let cur = self.read_lvalue(env, target, &parts)?;
                let rhs = self.eval(env, value)?;
                let mut v = self.binary(env, *op, &cur, &rhs)?;
                // Java 的复合赋值自带隐式窄化：`x += 0.5` 等价于 `x = (int)(x + 0.5)`。
                if let Expr::Var(name) = &**target {
                    if let Some(ty) = self.var_declared_type(name) {
                        v = narrow_numeric(&ty, v);
                    }
                }
                self.assign_with(env, target, v, parts)
            }
            Expr::Binary(op, l, r) => {
                match op {
                    BinOp::And => {
                        let lv = self.eval(env, l)?;
                        if !lv.truthy() {
                            return Ok(Value::Bool(false));
                        }
                        return Ok(Value::Bool(self.eval(env, r)?.truthy()));
                    }
                    BinOp::Or => {
                        let lv = self.eval(env, l)?;
                        if lv.truthy() {
                            return Ok(Value::Bool(true));
                        }
                        return Ok(Value::Bool(self.eval(env, r)?.truthy()));
                    }
                    _ => {}
                }
                let lv = self.eval(env, l)?;
                let rv = self.eval(env, r)?;
                self.binary(env, *op, &lv, &rv)
            }
            Expr::Unary(op, x) => {
                let v = self.eval(env, x)?;
                match op {
                    UnOp::Not => Ok(Value::Bool(!v.truthy())),
                    UnOp::Neg => match &v {
                        Value::Int(i) | Value::Byte(i) | Value::Short(i) => Ok(Value::Int(((*i as i32).wrapping_neg()) as i64)),
                        Value::Long(i) => Ok(Value::Long(i.wrapping_neg())),
                        Value::Float(f) => Ok(Value::Float(-f)),
                        Value::Float32(f) => Ok(Value::Float32(-f)),
                        Value::Char(c) => Ok(Value::Int(-(*c as i64))),
                        Value::Bool(b) => Ok(Value::Int(if *b { -1 } else { 0 })),
                        other => Err(format!("cannot apply unary minus to {}", type_name(other))),
                    },
                    UnOp::Plus => match &v {
                        Value::Int(_) | Value::Byte(_) | Value::Short(_) | Value::Long(_) | Value::Float(_) | Value::Float32(_) => Ok(v),
                        Value::Char(c) => Ok(Value::Int(*c as i64)),
                        other => Err(format!("cannot apply unary plus to {}", type_name(other))),
                    },
                    UnOp::BitNot => match int_operand(&v) {
                        Some(i) => Ok(if is_long(&v) {
                            Value::Long(!i)
                        } else {
                            Value::Int((!(i as i32)) as i64)
                        }),
                        None => Err(format!("cannot apply bitwise complement to {}", type_name(&v))),
                    },
                }
            }
            Expr::Ternary(c, a, b) => {
                if self.eval(env, c)?.truthy() {
                    self.eval(env, a)
                } else {
                    self.eval(env, b)
                }
            }
            Expr::Call(callee, args) => self.eval_call(env, callee, args),
            // 显式类型实参在运行期被擦除，调用方式与普通调用一致。
            Expr::TypedCall { callee, args, .. } => self.eval_call(env, callee, args),
            Expr::New(name, args) => {
                let vals = self.eval_args(env, args)?;
                self.create_instance(env, &name.raw, &vals)
            }
            Expr::NewAnon { base, args, def } => {
                let vals = self.eval_args(env, args)?;
                let key = match self.ensure_class(env, &base.raw)? {
                    Some(k) => k,
                    None => {
                        // Java 接口：用脚本方法闭包生成动态代理
                        let full = self.resolve_class_name(env, &base.raw);
                        if self.is_class(env, &full) && java::is_interface(env, &full) {
                            // 真正要转给代理的是「实现了接口方法的那个方法」，
                            // 不能取第一个非抽象方法：类体里可能先声明了辅助方法。
                            let m = def
                                .methods
                                .iter()
                                .find(|m| {
                                    !m.is_static && !m.is_abstract && java::has_method(env, &full, &m.name)
                                })
                                .or_else(|| {
                                    def.methods.iter().find(|m| !m.is_static && !m.is_abstract)
                                })
                                .cloned()
                                .ok_or_else(|| {
                                    format!("anonymous class {} does not implement its methods", base.raw)
                                })?;
                            // 类体登记成脚本类：接口方法之外，辅助方法 / 字段也要能
                            // 通过 `helper()` 调用（原先整个类体被丢掉，只留一个闭包）。
                            // 键带上解析器给的唯一序号，避免同一接口的多个匿名体互相覆盖。
                            let ordinal = def.name.rsplit('$').next().unwrap_or("0");
                            let anon_key = format!("{full}$anon{ordinal}");
                            if !self.classes.contains_key(&anon_key) {
                                let mut d = (**def).clone();
                                d.name = anon_key.clone();
                                d.super_name = None;
                                d.interfaces = vec![full.clone()];
                                self.classes.insert(
                                    anon_key.clone(),
                                    ClassInfo {
                                        def: d,
                                        statics: HashMap::new(),
                                        inited: true,
                                    },
                                );
                            }
                            // 匿名类字段用脚本实例承载：回调被多次调用时共享同一份字段
                            // （如播放按钮匿名类里的 `private MediaPlayer mp`）。
                            let inst = Rc::new(RefCell::new(ScriptInstance {
                                class: anon_key.clone(),
                                fields: HashMap::new(),
                                java_handle: None,
                            }));
                            self.anon_live
                                .entry(anon_key.clone())
                                .or_default()
                                .push(Rc::downgrade(&inst));
                            {
                                let outer = match self.this_stack.last() {
                                    Some(Value::ScriptObj(o))
                                        if o.borrow().class.contains("$anon") =>
                                    {
                                        Some(Value::ScriptObj(o.clone()))
                                    }
                                    _ => None,
                                };
                                let mut b = inst.borrow_mut();
                                for f in def.fields.iter().filter(|f| !f.is_static) {
                                    b.fields
                                        .insert(f.name.clone(), field_default(&f.ty));
                                }
                                if let Some(o) = outer {
                                    b.fields.insert("__outer".to_string(), o);
                                }
                            }
                            // 字段初始化表达式在外围作用域求值，此时 `this` 指向匿名实例。
                            let inits: Vec<FieldDef> = def
                                .fields
                                .iter()
                                .filter(|f| !f.is_static && f.init.is_some())
                                .cloned()
                                .collect();
                            self.this_stack.push(Value::ScriptObj(inst.clone()));
                            let mut init_err = None;
                            for f in &inits {
                                if let Some(e) = &f.init {
                                    match self.eval(env, e) {
                                        Ok(v) => {
                                            let v = coerce_decl(&f.ty, v);
                                            inst.borrow_mut().fields.insert(f.name.clone(), v);
                                        }
                                        Err(e) => {
                                            init_err = Some(e);
                                            break;
                                        }
                                    }
                                }
                            }
                            self.this_stack.pop();
                            if let Some(e) = init_err {
                                return Err(e);
                            }
                            let id = self.new_lambda_id();
                            let c = Rc::new(Closure {
                                id,
                                params: m.params.clone(),
                                body: Rc::new(self.clone_method_body(&m.body)),
                                captured: self.capture_frames(),
                                this_obj: Some(Value::ScriptObj(inst.clone())),
                                this_class: self.class_stack.last().cloned(),
                            });
                            self.lambdas.insert(id as usize, c);
                            self.pinned_lambdas.insert(id as usize);
                            return java::make_proxy(env, java::current_session(), id, &full);
                        }
                        if self.is_class(env, &full) {
                            // Java 类：宿主生成真实子类，方法回调走 token → 闭包。
                            return self.new_java_subclass(env, &full, format!("{full}$anon"), vals, def);
                        }
                        return Err(format!(
                            "an anonymous class may only extend a script class, script interface or Java interface: {}",
                            base.raw
                        ));
                    }
                };
                let mut d = (**def).clone();
                if self.classes.get(&key).map(|i| i.def.kind) == Some(ClassKind::Interface) {
                    d.interfaces = vec![key.clone()];
                } else {
                    d.super_name = Some(key.clone());
                }
                self.define_class(env, &d)?;
                self.create_instance(env, &d.name, &vals)
            }
            Expr::NewInner { outer, name, args } => {
                let outer_v = self.eval(env, outer)?;
                let vals = self.eval_args(env, args)?;
                // 优先按外围实例的实际类型拼接 `Outer$Inner`。
                let target = match &outer_v {
                    Value::ScriptObj(rc) => {
                        let cand = format!("{}${name}", rc.borrow().class);
                        if self.classes.contains_key(&cand) {
                            cand
                        } else {
                            name.clone()
                        }
                    }
                    _ => name.clone(),
                };
                let inst = self.create_instance(env, &target, &vals)?;
                if let (Value::ScriptObj(inner), Value::ScriptObj(outer_rc)) = (&inst, &outer_v) {
                    inner
                        .borrow_mut()
                        .fields
                        .insert("__outer".to_string(), Value::ScriptObj(outer_rc.clone()));
                }
                Ok(inst)
            }
            Expr::NewArray {
                elem_type,
                dims,
                init,
            } => self.build_array(env, &elem_type.raw, dims, init),
            Expr::Member(obj, name) => self.eval_member(env, obj, name),
            Expr::Index(obj, idx) => {
                let base = self.eval(env, obj)?;
                let i = self.eval(env, idx)?;
                let n = as_int(&i).ok_or_else(|| "array index must be an integer".to_string())?;
                self.read_index(env, &base, &i, n)
            }
            Expr::Cast(ty, inner) => {
                let v = self.eval(env, inner)?;
                self.cast_value(env, &type_ref_name(ty), v)
            }
            Expr::InstanceOf(inner, ty, binding) => {
                let v = self.eval(env, inner)?;
                let ok = self.instance_of(env, &v, ty);
                if ok {
                    if let Some(name) = binding {
                        self.declare_last(name, v);
                    }
                }
                Ok(Value::Bool(ok))
            }
            Expr::InstanceOfPattern(inner, pattern) => {
                let v = self.eval(env, inner)?;
                let mut binds = ScopeMap::default();
                let ok = self.match_pattern(env, &v, pattern, &mut binds)?;
                if ok {
                    for (name, val) in binds.into_vars() {
                        self.declare_last(&name, val);
                    }
                }
                Ok(Value::Bool(ok))
            }
            Expr::Switch { subject, sections } => {
                self.eval_switch_expr(env, subject, sections)
            }
            Expr::IncDec {
                target,
                delta,
                prefix,
            } => {
                // Var 目标的整数自增快路径：一次帧查找完成读值（省掉 read_lvalue
                // 的完整求值），直接写槽位。Int/Long 场景收口是恒等（byte/short
                // 声明的槽位存的是收口后的 Byte/Short，不会进入本路径），与通用
                // 路径 assign_with 的 coerce 结果一致。
                // Byte/Short/Char/Bool 与下标 / 成员目标走通用路径。
                if let Expr::Var(name) = &**target {
                    if let Some((frame, cur, _ty)) = self.var_slot_value(name) {
                        let new = match &cur {
                            Value::Int(i) => {
                                Some(Value::Int(((*i as i32).wrapping_add(*delta as i32)) as i64))
                            }
                            Value::Long(i) => Some(Value::Long(i.wrapping_add(*delta))),
                            _ => None,
                        };
                        if let Some(new) = new {
                            frame.borrow_mut().set(name, new.clone());
                            // 赋值结果按声明类型收口后再作为表达式值（`k++` 返回旧值，`++k` 返回收口后的新值）。
                            return Ok(if *prefix { new } else { cur });
                        }
                    }
                }
                // 下标与成员对象只求值一次（`a[i++]++` 与 Java 一致：写到 a[0]，i 变 1）。
                let parts = self.pre_eval_lvalue(env, target)?;
                let old = self.read_lvalue(env, target, &parts)?;
                let new = match &old {
                    Value::Int(i) | Value::Byte(i) | Value::Short(i) => {
                        Value::Int(((*i as i32).wrapping_add(*delta as i32)) as i64)
                    }
                    Value::Long(i) => Value::Long(i.wrapping_add(*delta)),
                    Value::Float(f) => Value::Float(*f + *delta as f64),
                    Value::Float32(f) => Value::Float32(*f + *delta as f32),
                    Value::Char(c) => {
                        // char 按无符号 16 位回绕，代理项也照常保留。
                        let code = (*c as i64).wrapping_add(*delta) as u16;
                        Value::Char(code)
                    }
                    Value::Bool(b) => Value::Int(if *b { 1 } else { 0 } + *delta),
                    other => {
                        return Err(format!("increment/decrement target must be a number, got {}", type_name(other)))
                    }
                };
                // 赋值结果按声明类型收口后再作为表达式值（`k++` 返回旧值，`++k` 返回收口后的新值）。
                let stored = self.assign_with(env, target, new, parts)?;
                Ok(if *prefix { stored } else { old })
            }
            Expr::This => match self.this_stack.last() {
                Some(v) => Ok(v.clone()),
                None => Err("this is only available at script top level or in instance members".to_string()),
            },
            Expr::Super => match self.this_stack.last() {
                // 顶层 `this` 是脚本对象，没有父类语义。
                Some(Value::ScriptObj(rc)) if rc.borrow().class == SCRIPT_THIS => {
                    Err("super is only available in instance members".to_string())
                }
                Some(v) => Ok(v.clone()),
                None => Err("super is only available in instance members".to_string()),
            },
            Expr::ClassLit(name) => {
                // `char[].class` / `String[][].class`：交给桥接层按组件类型构造数组 Class。
                if name.ends_with("[]") {
                    return java::class_object(env, name);
                }
                if let Some(key) = self.ensure_class(env, name)? {
                    Ok(Value::ClassRef(key))
                } else {
                    let full = self.resolve_class_name(env, name);
                    // Java 类型直接返回真实的 Class 对象，支持反射 API
                    if self.is_class(env, &full) {
                        java::class_object(env, &full)
                    } else {
                        Ok(Value::ClassRef(full))
                    }
                }
            }
            Expr::Lambda { params, body } => {
                let id = self.new_lambda_id();
                let c = Rc::new(Closure {
                    id,
                    params: params.clone(),
                    body: body.clone(),
                    captured: self.capture_frames(),
                    this_obj: self.this_stack.last().cloned(),
                    this_class: self.class_stack.last().cloned(),
                });
                // 不在这里登记：闭包随 Value 丢弃即释放，传给 Java 时由 proxy_for 登记
                Ok(Value::Lambda(c))
            }
            Expr::MethodRef(target, name) => {
                let t = self.eval(env, target)?;
                Ok(Value::MethodRef(Box::new(t), name.clone()))
            }
        }
    }

    fn build_array(
        &mut self,
        env: &mut JNIEnv,
        elem_type: &str,
        dims: &[Option<Expr>],
        init: &Option<Box<Expr>>,
    ) -> Result<Value, String> {
        if let Some(init) = init {
            let v = self.eval(env, init)?;
            // 外层数组的组件类型要带上剩余维度：`new int[][]{{1}}` 的外层组件是 `int[]`。
            let comp = format!("{elem_type}{}", "[]".repeat(dims.len().saturating_sub(1)));
            label_array(&v, &comp);
            return Ok(v);
        }
        let mut lens: Vec<usize> = Vec::new();
        for d in dims {
            match d {
                Some(e) => {
                    let v = self.eval(env, e)?;
                    let n = as_int(&v).ok_or_else(|| "array length must be an integer".to_string())?;
                    if n < 0 {
                        return Err("java.lang.NegativeArraySizeException".to_string());
                    }
                    lens.push(n as usize);
                }
                None => break,
            }
        }
        if lens.is_empty() {
            return Err(format!("array creation for {elem_type}[] is missing a length"));
        }
        Ok(build_array_dims(&lens, elem_type, dims.len()))
    }

    /// 判断运行时类型 `from` 能否赋给声明类型 `to`。
    /// 数组按组件类型递归比较（Java 数组协变），基本类型只认完全相同。
    fn type_assignable(&mut self, env: &mut JNIEnv, from: &str, to: &str) -> bool {
        let from = from.trim();
        let to = to.trim();
        if from == to {
            return true;
        }
        let (fa, ta) = (from.ends_with("[]"), to.ends_with("[]"));
        if fa || ta {
            if !(fa && ta) {
                return false;
            }
            return self.type_assignable(env, &from[..from.len() - 2], &to[..to.len() - 2]);
        }
        let (fs, ts) = (norm_type(from), norm_type(to));
        if fs == ts {
            return true;
        }
        if is_primitive_name(fs) || is_primitive_name(ts) {
            return false;
        }
        if matches!(ts, "Object" | "Cloneable" | "Serializable") {
            return true;
        }
        // 脚本类：沿继承链与接口判断。
        if let Some(key) = self.script_class_name(to) {
            return self.script_is_a(from, &key);
        }
        if self.classes.contains_key(from) {
            return self.script_is_a(from, ts) || self.script_is_a(from, to);
        }
        // Java 类：交给 Class.isAssignableFrom。
        let ff = self.resolve_class_name(env, from);
        let tt = self.resolve_class_name(env, to);
        java::is_assignable(env, &ff, &tt).unwrap_or(false)
    }

    /// 解析注解实例占位符 `@anno:所属类型:成员:序号`，取出注解声明。
    /// 成员为 `<class>` 时表示类型声明上的注解。
    fn annotation_decl(&self, spec: &str) -> Option<Annotation> {
        let mut it = spec.splitn(3, ':');
        let owner = it.next()?;
        let member = it.next()?;
        let idx: usize = it.next()?.parse().ok()?;
        let info = self.classes.get(owner)?;
        let list = if member == "<class>" {
            &info.def.annotations
        } else if let Some(m) = info.def.methods.iter().find(|m| m.name == member) {
            &m.annotations
        } else if let Some(f) = info.def.fields.iter().find(|f| f.name == member) {
            &f.annotations
        } else {
            return None;
        };
        list.get(idx).cloned()
    }

    /// 求值注解元素，返回（注解类型名, 元素列表）。省略元素名时按 `value` 处理。
    fn annotation_values(
        &mut self,
        env: &mut JNIEnv,
        spec: &str,
    ) -> Result<(String, Vec<(String, Value)>), String> {
        let ann = self
            .annotation_decl(spec)
            .ok_or_else(|| format!("unknown annotation instance: @anno:{spec}"))?;
        let tyname = self.script_class_name(&ann.name).unwrap_or(ann.name.clone());
        let mut out = Vec::new();
        for (k, e) in ann.args {
            let v = self.eval(env, &e)?;
            out.push((k.unwrap_or_else(|| "value".to_string()), v));
        }
        Ok((tyname, out))
    }

    /// `isAnnotationPresent`：比较注解类型名（全名与简单名都接受）。
    /// 成员为 `<class>` 表示类型声明上的注解。
    fn annotation_present(&self, owner: &str, member: &str, arg: Option<&Value>) -> bool {
        let want = match arg {
            Some(Value::ClassRef(n)) => n.as_str(),
            _ => return false,
        };
        let info = match self.classes.get(owner) {
            Some(i) => i,
            None => return false,
        };
        let list = if member == "<class>" {
            &info.def.annotations
        } else if let Some(m) = info.def.methods.iter().find(|m| m.name == member) {
            &m.annotations
        } else if let Some(f) = info.def.fields.iter().find(|f| f.name == member) {
            &f.annotations
        } else {
            return false;
        };
        let simple = |s: &str| s.rsplit('.').next().unwrap_or(s).to_string();
        list.iter()
            .any(|a| a.name == want || simple(&a.name) == simple(want))
    }

    fn instance_of(&mut self, env: &mut JNIEnv, v: &Value, ty: &str) -> bool {
        if ty.ends_with("[]") {
            return match v {
                Value::Array(a) => {
                    let from = array_class_name(a);
                    self.type_assignable(env, &from, ty)
                }
                // 没展开的 Java 数组。
                Value::Obj(_) => java::is_instance(env, v, ty),
                _ => false,
            };
        }
        let simple = ty.rsplit('.').next().unwrap_or(ty);
        // 反射占位符（@method:/@field:/@ctor:）对应的声明类型。
        if let Value::ClassRef(c) = v {
            let want = if c.starts_with("@method:") {
                Some("Method")
            } else if c.starts_with("@field:") {
                Some("Field")
            } else if c.starts_with("@ctor:") {
                Some("Constructor")
            } else if c.starts_with("@anno:") {
                Some("Annotation")
            } else {
                None
            };
            // `java.lang.reflect.Member` 只被 Method/Field/Constructor 实现；
            // 注解（@anno:）不属于 Member。
            let is_member = c.starts_with("@method:")
                || c.starts_with("@field:")
                || c.starts_with("@ctor:");
            if want == Some(simple) || (is_member && simple == "Member") {
                return true;
            }
        }
        match simple {
            "int" | "short" | "byte" | "long" | "Integer" | "Short" | "Byte" | "Long"
            | "Number" => return matches!(v, Value::Int(_) | Value::Byte(_) | Value::Short(_) | Value::Long(_) | Value::Char(_)),
            "float" | "double" | "Float" | "Double" => {
                return matches!(
                    v,
                    Value::Int(_) | Value::Byte(_) | Value::Short(_) | Value::Long(_) | Value::Float(_) | Value::Float32(_) | Value::Char(_)
                )
            }
            "boolean" | "Boolean" => return matches!(v, Value::Bool(_)),
            "char" | "Character" => return matches!(v, Value::Char(_)),
            "String" | "CharSequence" => return matches!(v, Value::Str(_)),
            "Class" => {
                return match v {
                    Value::ClassRef(_) => true,
                    Value::Obj(_) => java::is_instance(env, v, "java.lang.Class"),
                    _ => false,
                }
            }
            "Object" | "Cloneable" | "Serializable" => return !matches!(v, Value::Null),
            _ => {}
        }
        // 脚本层 interface：lambda 按 SAM 参数个数判断可赋值性，合成实例按继承链判断。
        if let Some(key) = self.script_class_name(ty) {
            if self.classes.get(&key).map(|i| i.def.kind) == Some(ClassKind::Interface) {
                return match v {
                    Value::Lambda(c) => {
                        self.script_iface_sam(&key, Some(c.params.len())).is_some()
                    }
                    Value::MethodRef(_, _) => self.script_iface_sam(&key, None).is_some(),
                    Value::ScriptObj(rc) => {
                        let cls = rc.borrow().class.clone();
                        self.script_is_a(&cls, &key)
                    }
                    _ => false,
                };
            }
        }
        // 脚本 lambda / 方法引用：按函数式接口的唯一抽象方法个数判断（bsh 的
        // `BshLambda.isAssignable`）。参数一律按 Object 绑定，没有更细的签名可比。
        if matches!(v, Value::Lambda(_) | Value::MethodRef(_, _)) {
            let full = self.resolve_class_name(env, ty);
            let arity = java::functional_arity(env, &full);
            return match v {
                Value::Lambda(c) => arity >= 0 && arity as usize == c.params.len(),
                _ => arity >= 0,
            };
        }
        if let Some(key) = self.script_class_name(ty) {
            return match v {
                Value::ScriptObj(rc) => {
                    let cls = rc.borrow().class.clone();
                    self.script_is_a(&cls, &key)
                }
                _ => false,
            };
        }
        match v {
            Value::Null => false,
            Value::ScriptObj(rc) => {
                // 脚本类可以通过 implements 声明 Java 接口，需沿继承链接口判断。
                let cls = rc.borrow().class.clone();
                if self.script_is_a(&cls, ty) {
                    return true;
                }
                let full = self.resolve_class_name(env, ty);
                self.script_is_a(&cls, &full)
            }
            Value::Obj(_) => {
                let full = self.resolve_class_name(env, ty);
                java::is_instance(env, v, &full)
            }
            _ => false,
        }
    }

    fn eval_member(
        &mut self,
        env: &mut JNIEnv,
        base: &Expr,
        name: &str,
    ) -> Result<Value, String> {
        if let Some(path) = dotted_path(base) {
            // 首段已是变量时，这是对象成员访问，不做类解析。
            if self.lookup_opt(dotted_head(&path)).is_none() {
                if let Some(key) = self.ensure_class(env, &path)? {
                    self.ensure_inited(env, &key)?;
                    if let Some(v) = self.get_static(&key, name) {
                        return Ok(v);
                    }
                    // 嵌套类型：Outer.Inner
                    if let Some(inner) = self.ensure_class(env, &format!("{path}.{name}"))? {
                        return Ok(Value::ClassRef(inner));
                    }
                    return Err(format!("{key} has no static field {name}"));
                }
                let full = self.resolve_class_name(env, &path);
                if self.is_class(env, &full) {
                    // Java 嵌套类型：Map.Entry 等
                    let nested = format!("{full}.{name}");
                    if self.is_class(env, &nested) {
                        return Ok(Value::ClassRef(nested));
                    }
                    return java::get_static_field(env, &full, name);
                }
            }
        }
        let base_v = self.eval(env, base)?;
        self.member_of(env, base_v, name)
    }

    /// 读取已求值对象 `base_v` 的成员 `name`（供左值读改写复用同一个对象）。
    fn member_of(
        &mut self,
        env: &mut JNIEnv,
        base_v: Value,
        name: &str,
    ) -> Result<Value, String> {
        match &base_v {
            Value::Str(s) => {
                if name == "length" {
                    Ok(Value::Int(str_len(s) as i64))
                } else {
                    Err(format!("No such field: {name} for class: String"))
                }
            }
            Value::Array(items) => {
                if name == "length" {
                    Ok(Value::Int(items.borrow().len() as i64))
                } else {
                    Err(format!("No such field: {name} for class: {}", array_class_name(items)))
                }
            }
            Value::ScriptObj(rc) => {
                let rc = rc.clone();
                let (field, class) = {
                    let b = rc.borrow();
                    (b.fields.get(name).cloned(), b.class.clone())
                };
                // bsh 兼容：`this.interpreter` 返回解释器句柄。
                // 脚本自己声明了同名字段或同名全局变量时以脚本的为准。
                if name == "interpreter" && field.is_none() {
                    if let Some(v) = self.global_get(name) {
                        return Ok(v);
                    }
                    return Ok(Value::ClassRef(INTERP_HANDLE.to_string()));
                }
                // 顶层 `this.x`：语义等价于直接读顶层变量 x。
                if class == SCRIPT_THIS {
                    if let Some(v) = self.global_get(name) {
                        return Ok(v);
                    }
                    return Err(format!("no variable named {name} at script top level"));
                }
                if let Some(v) = field {
                    return Ok(v);
                }
                if let Some(v) = self.get_static(&class, name) {
                    return Ok(v);
                }
                // 匿名继承 Java 类的实例：脚本字段未命中时回落到父类字段。
                if let Some(h) = rc.borrow().java_handle.clone() {
                    return java::get_field(env, &Value::Obj(h.into()), name);
                }
                Err(format!("No such field: {name} for class: {class}"))
            }
            Value::ClassRef(c) => {
                let c = c.clone();
                if self.classes.contains_key(&c) {
                    self.ensure_inited(env, &c)?;
                }
                if let Some(v) = self.get_static(&c, name) {
                    return Ok(v);
                }
                if let Some(inner) = self.script_class_name(&format!("{c}.{name}")) {
                    return Ok(Value::ClassRef(inner));
                }
                let full = self.resolve_class_name(env, &c);
                let nested = format!("{full}.{name}");
                if self.is_class(env, &nested) {
                    return Ok(Value::ClassRef(nested));
                }
                java::get_static_field(env, &full, name)
            }
            Value::Obj(_) if name == "length" && java::is_java_array(env, &base_v) => {
                Ok(Value::Int(java::java_array_len(env, &base_v).unwrap_or(0)))
            }
            Value::Obj(_) => java::get_field(env, &base_v, name),
            other => Err(format!("No such field: {name} for class: {}", type_name(other))),
        }
    }

    fn eval_call(
        &mut self,
        env: &mut JNIEnv,
        callee: &Expr,
        args: &[Expr],
    ) -> Result<Value, String> {
        if let Expr::Member(inner, method) = callee {
            if method == "print" || method == "println" {
                if let Expr::Member(owner, field) = inner.as_ref() {
                    if field == "out" || field == "err" {
                        if let Expr::Var(sys) = owner.as_ref() {
                            if sys == "System" {
                                return self.output(env, args, method == "println", field == "err");
                            }
                        }
                    }
                }
            }
        }
        match callee {
            Expr::Var(name) => self.call_by_name(env, name, args),
            Expr::Member(obj, name) => {
                if matches!(obj.as_ref(), Expr::Super) {
                    return self.call_super_method(env, name, args);
                }
                // 顶层 `this.f()` 等价于直接调用顶层函数 f()。
                if matches!(obj.as_ref(), Expr::This) && self.at_script_top() {
                    return self.call_by_name(env, name, args);
                }
                // `A.super.m()`：限定调用某个接口的默认方法。
                if let Expr::Member(inner, seg) = obj.as_ref() {
                    if seg == "super" {
                        if let Expr::Var(cls) = inner.as_ref() {
                            if self.lookup_opt(cls).is_none() {
                                if let Some(key) = self.script_class_name(cls) {
                                    return self
                                        .call_qualified_super_method(env, &key, name, args);
                                }
                            }
                        }
                    }
                }
                if let Some(path) = dotted_path(obj) {
                    // 首段是变量则说明是对象方法调用；否则先尝试当成类名做静态调用。
                    if self.lookup_opt(dotted_head(&path)).is_none() {
                        // 纯计算静态方法（`System.currentTimeMillis`、`Math.sqrt`…）：
                        // 不解析类名、不查 JVM、不进 Kotlin 反射，直接在 Rust 里算完。
                        // 热循环里每轮只剩实参求值，这是最接近原生速度的一段。
                        let mut vals_cache: Option<Vec<Value>> = None;
                        if java::is_pure_static(&path, name) && self.pure_static_visible(env, &path) {
                            let vals = self.eval_args(env, args)?;
                            if let Some(v) = java::builtin_static(&path, name, &vals) {
                                return Ok(v);
                            }
                            // 实参类型不匹配等情况仍需报原来的错，复用这次求值结果。
                            vals_cache = Some(vals);
                        }
                        // 脚本类优先：命中时不必再做 Java 类名解析（通配导入下每次都要查 JVM）。
                        let is_script = self.ensure_class(env, &path)?.is_some();
                        if is_script || {
                            let full = self.resolve_class_name(env, &path);
                            self.is_class(env, &full)
                        } {
                            let vals = match vals_cache {
                                Some(v) => v,
                                None => self.eval_args(env, args)?,
                            };
                            // `Class.forName` 只能看到 JVM 中的类；脚本类由解释器自行解析。
                            // 二参/三参形式（带 initialize、ClassLoader）同样支持，后两参忽略。
                            if name == "forName" && !vals.is_empty() {
                                if let Some(Value::Str(cn)) = vals.first() {
                                    let owner = path == "Class"
                                        || self.resolve_class_name(env, &path) == "java.lang.Class";
                                    if owner {
                                        if let Some(key) = self.script_class_name(cn) {
                                            return Ok(Value::ClassRef(key));
                                        }
                                    }
                                }
                            }
                            if self.classes.contains_key(&path) {
                                self.ensure_inited(env, &path)?;
                            }
                            if let Some(v) = self.call_static_script(env, &path, name, &vals)? {
                                return Ok(v);
                            }
                            let full = self.resolve_class_name(env, &path);
                            // 脚本类没有真实 Class，`Array.newInstance` 无从构造，给出明确提示。
                            if full == "java.lang.reflect.Array" && name == "newInstance" {
                                if let Some(Value::ClassRef(k)) = vals.first() {
                                    if self.classes.contains_key(k) {
                                        return Err(format!(
                                            "script class {k} has no real Class; cannot create an array with Array.newInstance"
                                        ));
                                    }
                                }
                            }
                            return java::call_static(env, &full, name, &vals);
                        }
                    }
                }
                let base = self.eval(env, obj)?;
                let vals = self.eval_args(env, args)?;
                self.invoke_value_method(env, &base, name, &vals)
            }
            _ => {
                let base = self.eval(env, callee)?;
                let vals = self.eval_args(env, args)?;
                self.call_value(env, &base, &vals)
            }
        }
    }

    /// 静态快路径是否可用：脚本里声明了同名类、或 import / 全名指向别的类时不走，
    /// 保证名字解析规则不变。
    fn pure_static_visible(&mut self, env: &mut JNIEnv, path: &str) -> bool {
        if self.classes.contains_key(path) {
            return false;
        }
        let simple = path.rsplit('.').next().unwrap_or(path);
        // 以内建类为默认语义，但只允许解析结果正好是它本身。
        let canonical = match java::builtin_class_path(simple) {
            Some(c) => c,
            None => return false,
        };
        if let Some(full) = self.imports.get(path) {
            // `import com.foo.Math;` 会把简单名指向别的类。
            return full == canonical;
        }
        if path.contains('.') {
            // `com.foo.Math.sqrt` 不能按 `java.lang.Math` 算。
            return path == canonical;
        }
        if let Some(hidden) = self.shadowed_names.get(path) {
            return !*hidden;
        }
        // 通配符导入可能引入同名类：`import com.foo.*;` 且 `com.foo.Math` 存在时，
        // `Math.sqrt` 必须按通配符解析，不能落到 `java.lang.Math` 的内建快路径。
        let hidden = (0..self.wildcards.len())
            .any(|i| {
                let cand = format!("{}.{}", self.wildcards[i], path);
                self.is_class(env, &cand)
            });
        self.shadowed_names.insert(path.to_string(), hidden);
        !hidden
    }

    fn call_by_name(
        &mut self,
        env: &mut JNIEnv,
        name: &str,
        args: &[Expr],
    ) -> Result<Value, String> {
        // 1) 变量里的 Lambda / 方法引用
        if let Some(v) = self.lookup_opt(name) {
            if matches!(v, Value::Lambda(_) | Value::MethodRef(_, _)) {
                let vals = self.eval_args(env, args)?;
                return self.call_value(env, &v, &vals);
            }
        }
        // 2) 当前实例的方法
        let this_rc = match self.this_stack.last() {
            Some(Value::ScriptObj(rc)) => Some(rc.clone()),
            _ => None,
        };
        // 同一次调用中实参只求值一次：重载选择失败时要继续尝试后续分支。
        let mut cache: Option<Vec<Value>> = None;
        // 类名只取一次，供下面的实例方法与内建方法两条分支共用。
        let this_class = this_rc.as_ref().map(|rc| rc.borrow().class.clone());
        if let (Some(rc), Some(class)) = (this_rc.as_ref(), this_class.as_ref()) {
            if self.has_instance_method(class, name) {
                let vals = self.args_cached(env, &mut cache, args)?;
                if let Some((owner, m)) = self.find_method_owner(env, class, name, &vals) {
                    if !m.is_static {
                        let this = Value::ScriptObj(rc.clone());
                        return self.exec_method(env, &owner, &this, &m, &vals);
                    }
                }
            }
        }
        // 2.5) 实例内建方法：Object 的 toString/equals/hashCode/getClass，枚举的 name/ordinal/compareTo
        if let (Some(rc), Some(class)) = (this_rc, this_class.as_ref()) {
            // 枚举判断要遍历继承链，只对枚举特有方法名做。
            let builtin = matches!(name, "toString" | "equals" | "hashCode" | "getClass")
                || (matches!(name, "name" | "ordinal" | "compareTo")
                    && self.is_enum_class(class));
            if builtin {
                let vals = self.args_cached(env, &mut cache, args)?;
                return self.invoke_value_method(env, &Value::ScriptObj(rc), name, &vals);
            }
        }
        // 3) 所在类（含外围类）的静态方法。顶层调用时类栈为空，不克隆。
        if !self.class_stack.is_empty() {
            let chain = self.class_stack.clone();
            for cls in chain.iter().rev() {
                for c in enclosing_classes(cls) {
                    if self.has_static_method(&c, name) {
                        let vals = self.args_cached(env, &mut cache, args)?;
                        if let Some((owner, m)) = self.find_static_method(env, &c, name, &vals) {
                            return self.exec_static_method(env, &owner, &m, &vals);
                        }
                    }
                }
            }
        }
        // 4) 顶层函数
        if self.funcs.contains_key(name) {
            let vals = self.args_cached(env, &mut cache, args)?;
            if let Some(f) = self.find_func(env, name, &vals) {
                return self.exec_func(env, &f, &vals);
            }
        }
        // 4.5) 宿主注入的顶层函数（脚本函数优先，同名时已被上面命中）
        if let Some((receiver, method)) = self.host_funcs.get(name).cloned() {
            let vals = self.args_cached(env, &mut cache, args)?;
            // 宿主函数在 Java 侧按 `receiver.method` 调用；失败时补上脚本里的函数名，
            // 否则错误里只剩 Java 方法名，按名字调用时定位不到是哪个注入函数。
            return java::invoke(env, &receiver, &method, &vals)
                .map_err(|e| format!("host function {name} failed: {e}"));
        }
        // 5) 内建（脚本定义与宿主注入的函数优先，不会被这里遮蔽）
        if self.at_script_top() && is_script_this_builtin(name) {
            if let Some(Value::ScriptObj(rc)) = self.this_stack.last().cloned() {
                let vals = self.eval_args(env, args)?;
                if let Some(r) = self.script_this_builtin(env, &rc, name, &vals) {
                    return r;
                }
            }
        }
        match name {
            // 脚本里直接调用 print 时同样换行（不必自己加 `\n`）；
            // Java 的 `System.out.print` 仍保持不换行的原语义。
            "print" => return self.output(env, args, true, false),
            // 自检专用：宿主是 debug 包的 ScriptProbe 时才启用（见 Session::probe_hooks），
            // 主动触发一次 Rust panic，验证 panic 之后的复位。
            "__rbsh_panic" if self.probe_hooks => panic!("panic requested by script (debug probe)"),
            // 自检用：当前线程上还没归还的句柄槽数（见 java::enter_native 的说明）。
            "__rbsh_pending" if self.probe_hooks => {
                return Ok(Value::Int(java::pending_release_count() as i64))
            }
            "println" => return self.output(env, args, true, false),
            "eval" => {
                let vals = self.eval_args(env, args)?;
                return self.eval_source(env, &vals);
            }
            _ => {}
        }
        // 6) 静态导入
        let mut last_err: Option<String> = None;
        // 先筛出候选下标：循环体里 eval_args 需要 &mut self，不能一直借用 self.static_imports。
        let candidates: Vec<usize> = (0..self.static_imports.len())
            .filter(|i| match &self.static_imports[*i].1 {
                Some(m) => m == name,
                None => true,
            })
            .collect();
        for i in candidates {
            let cls = self.static_imports[i].0.clone();
            let vals = self.eval_args(env, args)?;
            match java::call_static(env, &cls, name, &vals) {
                Ok(v) => return Ok(v),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| format!("No such method: {name}")))
    }

    fn call_super_method(
        &mut self,
        env: &mut JNIEnv,
        name: &str,
        args: &[Expr],
    ) -> Result<Value, String> {
        let this = match self.this_stack.last() {
            Some(v) => v.clone(),
            None => return Err("super is only available in instance members".to_string()),
        };
        let class = match &this {
            Value::ScriptObj(rc) => rc.borrow().class.clone(),
            _ => String::new(),
        };
        let sup = self
            .classes
            .get(&class)
            .and_then(|i| i.def.super_name.clone());
        if let Some(sup) = sup {
            let vals = self.eval_args(env, args)?;
            if let Some((owner, m)) = self.find_method_owner(env, &sup, name, &vals) {
                return self.exec_method(env, &owner, &this, &m, &vals);
            }
        }
        // 父类是 Java 类：对 Java 父类做非虚调用，不经过子类的重写。
        let java_super = match &this {
            Value::ScriptObj(rc) => {
                let b = rc.borrow();
                self.java_super_names
                    .get(&b.class)
                    .cloned()
                    .map(|s| (s, b.java_handle.clone()))
            }
            _ => None,
        };
        if let Some((super_class, Some(handle))) = java_super {
            let vals = self.eval_args(env, args)?;
            return java::super_invoke(env, &handle, &super_class, name, &vals);
        }
        Err(format!("the superclass has no method {name}"))
    }

    /// `A.super.m()`：只在接口 A 自身的继承链中查找默认方法，跳过实现类。
    fn call_qualified_super_method(
        &mut self,
        env: &mut JNIEnv,
        iface: &str,
        name: &str,
        args: &[Expr],
    ) -> Result<Value, String> {
        let this = match self.this_stack.last() {
            Some(v) => v.clone(),
            None => return Err("super is only available in instance members".to_string()),
        };
        let vals = self.eval_args(env, args)?;
        if let Some((owner, m)) = self.find_method_owner(env, iface, name, &vals) {
            return self.exec_method(env, &owner, &this, &m, &vals);
        }
        Err(format!("{iface} has no method {name}"))
    }

    /// 读取字段占位符对应的值：实例字段优先，静态字段兜底。
    fn field_value(
        &mut self,
        owner: &str,
        fname: &str,
        recv: Option<&Value>,
    ) -> Result<Value, String> {
        match recv {
            Some(Value::ScriptObj(rc)) => {
                let found = rc.borrow().fields.get(fname).cloned();
                match found {
                    Some(v) => Ok(v),
                    None => self
                        .get_static(owner, fname)
                        .ok_or_else(|| format!("{owner} has no field {fname}")),
                }
            }
            _ => self
                .get_static(owner, fname)
                .ok_or_else(|| format!("{owner} has no static field {fname}")),
        }
    }

    /// 写入字段占位符对应的值：脚本对象写实例字段，其余写静态字段。
    fn field_write(
        &mut self,
        owner: &str,
        fname: &str,
        recv: Option<&Value>,
        v: Value,
    ) -> Result<Value, String> {
        match recv {
            Some(Value::ScriptObj(rc)) => {
                rc.borrow_mut().fields.insert(fname.to_string(), v);
            }
            _ => {
                if !self.set_static(owner, fname, v.clone()) {
                    self.put_static(owner, fname, v);
                }
            }
        }
        Ok(Value::Null)
    }

    fn invoke_value_method(
        &mut self,
        env: &mut JNIEnv,
        base: &Value,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        match base {
            Value::Str(s) => self.string_method(env, s, name, vals),
            Value::Char(c) => self.char_method(env, *c, name, vals),
            Value::Array(items) => match name {
                "length" => Ok(Value::Int(items.borrow().len() as i64)),
                "clone" => {
                    let copy = items.borrow().clone();
                    let out = ArrayVal::new(copy);
                    if let Some(elem) = items.elem_type() {
                        out.set_elem(&elem);
                    }
                    Ok(Value::Array(out))
                }
                "toString" => Ok(Value::Str(display(env, base).into())),
                // 数组也是 Object：按元素推断组件类型，返回真实的数组 Class。
                "getClass" => {
                    let cname = array_class_name(items);
                    java::class_object(env, &cname)
                }
                "hashCode" => Ok(Value::Int(
                    (Rc::as_ptr(items) as usize as i64 as i32) as i64,
                )),
                "equals" => {
                    let same = match vals.first() {
                        Some(Value::Array(o)) => Rc::ptr_eq(items, o),
                        _ => false,
                    };
                    Ok(Value::Bool(same))
                }
                _ => Err(method_not_found(env, &array_class_name(items), name, vals)),
            },
            Value::Obj(_) => java::invoke(env, base, name, vals),
            Value::ScriptObj(rc) => {
                let rc = rc.clone();
                let class = rc.borrow().class.clone();
                if class == SCRIPT_THIS {
                    // 顶层 `this` 的 BeanShell 风格内建方法（`var t = this; t.xxx()` 也走这里）
                    if let Some(r) = self.script_this_builtin(env, &rc, name, vals) {
                        return r;
                    }
                    // bsh 的 `this.getClass()` 是真实 Class，取其 classLoader 才有意义。
                    if name == "getClass" {
                        return java::class_object(env, "me.lengyu.rbsh.engine.BshEngine")
                            .or_else(|_| Ok(Value::ClassRef(class.clone())));
                    }
                    // 顶层脚本函数：`<script>` 不在 `classes` 里，`find_method_owner` 永远查不到，
                    // 必须回落到顶层函数表。`this.getInterface(...)` 生成的代理、以及
                    // `NativeBsh.scriptCall` 的回调都走到这里，否则同一份脚本里
                    // `this.run()` 能调、代理上 `run()` 却报 "<script> has no method run"。
                    if self.funcs.contains_key(name) || self.host_funcs.contains_key(name) {
                        // 顶层函数的 `this` 就是脚本对象自身。从宿主线程回调时 this_stack 是空的，
                        // 不补上的话函数体里的 `this.xxx` 会报 "this is only available ..."。
                        self.this_stack.push(Value::ScriptObj(rc.clone()));
                        let r = self.call_function(env, name, vals);
                        self.this_stack.pop();
                        return r;
                    }
                }
                // 脚本 lambda 实现的脚本 interface：SAM 调用转给绑定的闭包 / 方法引用。
                let bound = {
                    let b = rc.borrow();
                    match b.fields.get("__lambda") {
                        Some(f) => b.fields.get("__lambda_sam").and_then(|s| match s {
                            Value::Str(n) => Some((f.clone(), n.clone())),
                            _ => None,
                        }),
                        None => None,
                    }
                };
                if let Some((f, sam)) = bound {
                    if name == &*sam {
                        return self.call_value(env, &f, vals);
                    }
                }
                if let Some((owner, m)) = self.find_method_owner(env, &class, name, vals) {
                    if !m.is_static {
                        let this = Value::ScriptObj(rc.clone());
                        return self.exec_method(env, &owner, &this, &m, vals);
                    }
                }
                // Java 允许经实例引用调用静态方法（`obj.staticMethod()`）；
                // 实例方法表里没有静态方法，需要单独按对象的类查一遍。
                if let Some((owner, m)) = self.find_static_method(env, &class, name, vals) {
                    return self.exec_static_method(env, &owner, &m, vals);
                }
                // 脚本方法未命中：匿名继承 Java 类的实例回落到父类实现
                // （`this.getWidth()` / `this.setAlpha()` 等）。
                if let Some(h) = rc.borrow().java_handle.clone() {
                    return java::invoke(env, &Value::Obj(h.into()), name, vals);
                }
                if self.class_is_record(&class) {
                    let comps = self.record_components(&class);
                    match name {
                        "toString" => {
                            return Ok(Value::Str(self.record_string(env, &rc, &comps).into()))
                        }
                        "equals" => {
                            let same = match vals.first() {
                                Some(Value::ScriptObj(other)) => {
                                    if other.borrow().class != class {
                                        false
                                    } else {
                                        let mut ok = true;
                                        for c in &comps {
                                            let a = rc
                                                .borrow()
                                                .fields
                                                .get(c)
                                                .cloned()
                                                .unwrap_or(Value::Null);
                                            let b = other
                                                .borrow()
                                                .fields
                                                .get(c)
                                                .cloned()
                                                .unwrap_or(Value::Null);
                                            if !eq_values(&mut *env, &a, &b) {
                                                ok = false;
                                                break;
                                            }
                                        }
                                        ok
                                    }
                                }
                                _ => false,
                            };
                            return Ok(Value::Bool(same));
                        }
                        "hashCode" => {
                            let h = self.record_hash(env, &rc, &comps);
                            return Ok(Value::Int(h));
                        }
                        _ => {}
                    }
                }
                match name {
                    "toString" => Ok(Value::Str(self.instance_string(env, &rc).into())),
                    "getClass" => Ok(Value::ClassRef(class.clone())),
                    "equals" => Ok(Value::Bool(match vals.first() {
                        Some(Value::ScriptObj(other)) => Rc::ptr_eq(&rc, other),
                        _ => false,
                    })),
                    "hashCode" => Ok(Value::Int(Rc::as_ptr(&rc) as usize as i64)),
                    "name" => {
                        let b = rc.borrow();
                        match b.fields.get("__name") {
                            Some(Value::Str(s)) => Ok(Value::Str(s.clone())),
                            _ => Ok(Value::Null),
                        }
                    }
                    "ordinal" => {
                        let b = rc.borrow();
                        match b.fields.get("__ordinal") {
                            Some(Value::Int(i)) => Ok(Value::Int(*i)),
                            _ => Ok(Value::Int(-1)),
                        }
                    }
                    "compareTo" => {
                        // 按 ordinal 比较只对枚举成立；普通对象没定义 compareTo 就应当报错，
                        // 而不是把双方都当成 0 静默返回“相等”。
                        if !rc.borrow().fields.contains_key("__ordinal") {
                            return Err(format!(
                                "cannot resolve method: compareTo({}) on class {class}",
                                vals.iter().map(type_name).collect::<Vec<_>>().join(", ")
                            ));
                        }
                        let mine = {
                            let b = rc.borrow();
                            match b.fields.get("__ordinal") {
                                Some(Value::Int(i) | Value::Byte(i) | Value::Short(i)) => *i,
                                _ => 0,
                            }
                        };
                        let other = match vals.first() {
                            Some(Value::ScriptObj(o)) => {
                                let b = o.borrow();
                                match b.fields.get("__ordinal") {
                                    Some(Value::Int(i) | Value::Byte(i) | Value::Short(i)) => *i,
                                    _ => 0,
                                }
                            }
                            _ => 0,
                        };
                        Ok(Value::Int(mine - other))
                    }
                    _ => Err(method_not_found(env, &class, name, vals)),
                }
            }
            Value::ClassRef(c) => {
                let c = c.clone();
                // bsh 兼容的 `this.interpreter` 句柄：只实现插件里常用的几个方法。
                if c == INTERP_HANDLE {
                    return match name {
                        "eval" => self.eval_source(env, vals),
                        "set" => {
                            let var = match vals.first() {
                                Some(Value::Str(s)) => s.clone(),
                                _ => return Err("interpreter.set requires (name, value)".to_string()),
                            };
                            let v = vals.get(1).cloned().unwrap_or(Value::Null);
                            if self.scopes.is_empty() {
                                self.scopes.push(new_scope());
                            }
                            self.scopes[0].borrow_mut().insert(var.to_string(), v);
                            Ok(Value::Null)
                        }
                        "get" => Ok(match vals.first() {
                            Some(Value::Str(s)) => self.global_get(s).unwrap_or(Value::Null),
                            _ => Value::Null,
                        }),
                        "source" => {
                            let path = match vals.first() {
                                Some(Value::Str(s)) => s.to_string(),
                                _ => return Err("interpreter.source requires a path".to_string()),
                            };
                            let src = std::fs::read_to_string(&path)
                                .map_err(|e| format!("interpreter.source: {e}"))?;
                            let p = PathBuf::from(&path);
                            let root = p.parent().map(|d| d.to_path_buf());
                            self.run_file(env, &src, Some(p), root)?;
                            Ok(self.last_value.clone())
                        }
                        "getNameSpace" => Ok(Value::ScriptObj(self.script_this.clone())),
                        _ => Err(format!("Interpreter has no method {name}")),
                    };
                }
                // 注解实例占位符：@anno:所属类型:成员:序号
                if let Some(rest) = c.strip_prefix("@anno:") {
                    let (tyname, elements) = self.annotation_values(env, rest)?;
                    return match name {
                        "annotationType" => Ok(Value::ClassRef(tyname)),
                        "toString" => Ok(Value::Str(format!(
                            "@{}",
                            tyname.rsplit('.').next().unwrap_or(&tyname)
                        ).into())),
                        "hashCode" => Ok(Value::Int(
                            elements.len() as i64 * 31 + tyname.len() as i64,
                        )),
                        "equals" => Ok(Value::Bool(match vals.first() {
                            Some(Value::ClassRef(o)) => *o == c,
                            _ => false,
                        })),
                        // 其余方法名按注解元素读取，例如 `a.value()`。
                        el => match elements.iter().find(|(k, _)| k == el) {
                            Some((_, v)) => Ok(v.clone()),
                            None => Err(format!("Annotation has no method {el}")),
                        },
                    };
                }
                // getMethod 返回的方法占位符：@method:声明类:方法名
                if let Some(rest) = c.strip_prefix("@method:") {
                    let mut parts = rest.splitn(2, ':');
                    let owner = parts.next().unwrap_or("").to_string();
                    let mname = parts.next().unwrap_or("").to_string();
                    return match name {
                        "getName" => Ok(Value::Str(mname.into())),
                        "getDeclaringClass" => Ok(Value::ClassRef(owner)),
                        "toString" => Ok(Value::Str(format!("{owner}.{mname}()").into())),
                        "isAnnotationPresent" => Ok(Value::Bool(self.annotation_present(
                            &owner,
                            &mname,
                            vals.first(),
                        ))),
                        "getDeclaredAnnotations" | "getAnnotations" => {
                            let count = self
                                .classes
                                .get(&owner)
                                .and_then(|i| i.def.methods.iter().find(|m| m.name == mname))
                                .map(|m| m.annotations.len())
                                .unwrap_or(0);
                            let list: Vec<Value> = (0..count)
                                .map(|i| Value::ClassRef(format!("@anno:{owner}:{mname}:{i}")))
                                .collect();
                            return Ok(Value::Array(ArrayVal::typed(
                                list,
                                "java.lang.annotation.Annotation",
                            )));
                        }
                        "hashCode" => Ok(Value::Int(
                            (owner.len() as i64) * 31 + mname.len() as i64,
                        )),
                        "equals" => Ok(Value::Bool(match vals.first() {
                            Some(Value::ClassRef(o)) => *o == c,
                            _ => false,
                        })),
                        "invoke" => {
                            let target = vals.first().cloned().unwrap_or(Value::Null);
                            let rest = if vals.len() > 1 {
                                vals[1..].to_vec()
                            } else {
                                Vec::new()
                            };
                            // 注解元素方法：`vm.invoke(a)` 读回元素值。
                            if let Value::ClassRef(t) = &target {
                                if let Some(spec) = t.strip_prefix("@anno:") {
                                    let (_, elements) = self.annotation_values(env, spec)?;
                                    return match elements.iter().find(|(k, _)| *k == mname) {
                                        Some((_, v)) => Ok(v.clone()),
                                        None => Err(format!(
                                            "Annotation has no element {mname}"
                                        )),
                                    };
                                }
                            }
                            match &target {
                                // 静态方法：`m.invoke(null, ...)`
                                Value::Null => {
                                    if let Some((o, m)) = self.find_static_method(env, &owner, &mname, &rest) {
                                        return self.exec_static_method(env, &o, &m, &rest);
                                    }
                                    Err(format!(
                                        "java.lang.NoSuchMethodException: {owner}.{mname}()"
                                    ))
                                }
                                Value::ScriptObj(rc) => {
                                    let class = rc.borrow().class.clone();
                                    if let Some((o, m)) = self.find_method_owner(env, &class, &mname, &rest) {
                                        return self.exec_method(env, &o, &target, &m, &rest);
                                    }
                                    Err(format!("{class} has no method {mname}"))
                                }
                                Value::Obj(_) => java::invoke(env, &target, &mname, &rest),
                                _ => Err(format!(
                                    "java.lang.IllegalArgumentException: invalid invocation target for {owner}.{mname}()"
                                )),
                            }
                        }
                        "getParameterTypes" => {
                            let names = self.method_param_types(env, &owner, &mname);
                            return Ok(Value::Array(ArrayVal::typed(
                                names.into_iter().map(Value::ClassRef).collect(),
                                "java.lang.Class",
                            )));
                        }
                        "getReturnType" => {
                            return Ok(match self.method_return_type(env, &owner, &mname) {
                                Some(t) => Value::ClassRef(t),
                                None => Value::Null,
                            });
                        }
                        "getModifiers" => {
                            let m = self.method_modifiers(env, &owner, &mname);
                            return Ok(Value::Int(m as i64));
                        }
                        "isVarArgs" => return Ok(Value::Bool(self.method_is_varargs(&owner, &mname))),
                        // 反射访问控制：脚本侧本来就不做私有校验，`setAccessible` 视为成功。
                        "setAccessible" => Ok(Value::Null),
                        "isAccessible" | "trySetAccessible" => Ok(Value::Bool(true)),
                        _ => Err(format!("Method has no method {name}")),
                    };
                }
                // getDeclaredField / getField 返回的字段占位符：@field:声明类:字段名
                if let Some(rest) = c.strip_prefix("@field:") {
                    let mut parts = rest.splitn(2, ':');
                    let owner = parts.next().unwrap_or("").to_string();
                    let fname = parts.next().unwrap_or("").to_string();
                    return match name {
                        "getName" => Ok(Value::Str(fname.into())),
                        "getDeclaringClass" => Ok(Value::ClassRef(owner)),
                        "toString" => Ok(Value::Str(format!("{owner}.{fname}").into())),
                        "isAnnotationPresent" => Ok(Value::Bool(self.annotation_present(
                            &owner,
                            &fname,
                            vals.first(),
                        ))),
                        "hashCode" => Ok(Value::Int(
                            (owner.len() as i64) * 31 + fname.len() as i64,
                        )),
                        "equals" => Ok(Value::Bool(match vals.first() {
                            Some(Value::ClassRef(o)) => *o == c,
                            _ => false,
                        })),
                        "get" => {
                            let cur = self.field_value(&owner, &fname, vals.first())?;
                            Ok(cur)
                        },
                        // 基础类型专用 getter：按值做数值/字符/布尔转换。
                        "getInt" | "getShort" | "getByte" | "getLong" | "getFloat" | "getDouble"
                        | "getBoolean" | "getChar" => {
                            let cur = self.field_value(&owner, &fname, vals.first())?;
                            let out = match name {
                                "getInt" => field_to_i64(&cur).map(|i| Value::Int(i as i32 as i64)),
                                "getShort" => field_to_i64(&cur).map(|i| Value::Int(i as i16 as i64)),
                                "getByte" => field_to_i64(&cur).map(|i| Value::Int(i as i8 as i64)),
                                "getLong" => field_to_i64(&cur).map(Value::Long),
                                "getFloat" => field_to_f64(&cur).map(|f| Value::Float32(f as f32)),
                                "getDouble" => field_to_f64(&cur).map(Value::Float),
                                "getChar" => match cur {
                                    Value::Char(c) => Some(Value::Char(c)),
                                    // getChar 按 16 位无符号截断，代理项范围也照原样保留。
                                    _ => field_to_i64(&cur).map(|i| Value::Char(i as u16)),
                                },
                                _ => match cur {
                                    Value::Bool(b) => Some(Value::Bool(b)),
                                    _ => field_to_i64(&cur).map(|i| Value::Bool(i != 0)),
                                },
                            };
                            out.ok_or_else(|| {
                                format!(
                                    "java.lang.IllegalArgumentException: cannot read the value of field {owner}.{fname} as {}",
                                    &name[3..]
                                )
                            })
                        }
                        "set" => match (vals.first(), vals.get(1)) {
                            (_, Some(v)) => self.field_write(&owner, &fname, vals.first(), v.clone()),
                            _ => Err("Field.set requires two arguments".to_string()),
                        },
                        // 基础类型专用 setter：统一转成目标类型后写入。
                        "setInt" | "setShort" | "setByte" | "setLong" | "setFloat" | "setDouble"
                        | "setBoolean" | "setChar" => match vals.get(1) {
                            Some(v) if vals.len() >= 2 => {
                                let conv = match name {
                                    "setInt" => field_to_i64(v).map(|i| Value::Int(i as i32 as i64)),
                                    "setShort" => field_to_i64(v).map(|i| Value::Int(i as i16 as i64)),
                                    "setByte" => field_to_i64(v).map(|i| Value::Int(i as i8 as i64)),
                                    "setLong" => field_to_i64(v).map(Value::Long),
                                    "setFloat" => field_to_f64(v).map(|f| Value::Float32(f as f32)),
                                    "setDouble" => field_to_f64(v).map(Value::Float),
                                    "setChar" => match v {
                                        Value::Char(c) => Some(Value::Char(*c)),
                                        _ => field_to_i64(v).map(|i| Value::Char(i as u16)),
                                    },
                                    _ => match v {
                                        Value::Bool(b) => Some(Value::Bool(*b)),
                                        _ => field_to_i64(v).map(|i| Value::Bool(i != 0)),
                                    },
                                };
                                match conv {
                                    Some(v) => self.field_write(
                                        &owner,
                                        &fname,
                                        vals.first(),
                                        v,
                                    ),
                                    None => Err(format!(
                                        "java.lang.IllegalArgumentException: cannot write the argument as {} to field {owner}.{fname}",
                                        &name[3..]
                                    )),
                                }
                            }
                            _ => Err(format!("Field.{name} requires two arguments")),
                        },
                        // 字段占位符直接读写内存，不做访问控制，`setAccessible` 视为成功。
                        "setAccessible" => Ok(Value::Null),
                        "isAccessible" | "trySetAccessible" => Ok(Value::Bool(true)),
                        _ => Err(format!("Field has no method {name}")),
                    };
                }
                // getDeclaredConstructor / `Class::new` 返回的构造器占位符：@ctor:类名
                if let Some(owner) = c.strip_prefix("@ctor:") {
                    let owner = owner.to_string();
                    return match name {
                        "newInstance" => self.create_instance(env, &owner, vals),
                        "getDeclaringClass" => Ok(Value::ClassRef(owner)),
                        "getParameterTypes" => {
                            Ok(Value::Array(ArrayVal::typed(Vec::new(), "java.lang.Class")))
                        }
                        "toString" => Ok(Value::Str(format!("{owner}()").into())),
                        "hashCode" => Ok(Value::Int(owner.len() as i64 * 31)),
                        "equals" => Ok(Value::Bool(match vals.first() {
                            Some(Value::ClassRef(o)) => *o == c,
                            _ => false,
                        })),
                        "setAccessible" => Ok(Value::Null),
                        "isAccessible" | "trySetAccessible" => Ok(Value::Bool(true)),
                        _ => Err(format!("Constructor has no method {name}")),
                    };
                }
                match name {
                    "getSimpleName" => {
                        let simple = c.rsplit(['.', '$']).next().unwrap_or(&c).to_string();
                        return Ok(Value::Str(simple.into()));
                    }
                    "getName" => {
                        if self.classes.contains_key(&c) {
                            return Ok(Value::Str(c.clone().into()));
                        }
                        let full = self.resolve_class_name(env, &c);
                        return Ok(Value::Str(full.into()));
                    }
                    "isInterface" => {
                        if let Some(info) = self.classes.get(&c) {
                            return Ok(Value::Bool(info.def.kind == ClassKind::Interface));
                        }
                        let full = self.resolve_class_name(env, &c);
                        return Ok(Value::Bool(java::is_interface(env, &full)));
                    }
                    "isAnnotationPresent" => {
                        return Ok(Value::Bool(self.annotation_present(
                            &c,
                            "<class>",
                            vals.first(),
                        )))
                    }
                    "getDeclaredAnnotations" | "getAnnotations" => {
                        let count = self
                            .classes
                            .get(&c)
                            .map(|i| i.def.annotations.len())
                            .unwrap_or(0);
                        let list: Vec<Value> = (0..count)
                            .map(|i| Value::ClassRef(format!("@anno:{c}:<class>:{i}")))
                            .collect();
                        return Ok(Value::Array(ArrayVal::typed(
                            list,
                            "java.lang.annotation.Annotation",
                        )));
                    }
                    "getAnnotation" => {
                        let want = match vals.first() {
                            Some(Value::ClassRef(n)) => n.clone(),
                            _ => return Ok(Value::Null),
                        };
                        let simple = |s: &str| s.rsplit('.').next().unwrap_or(s).to_string();
                        let count = self
                            .classes
                            .get(&c)
                            .map(|i| i.def.annotations.len())
                            .unwrap_or(0);
                        for i in 0..count {
                            let spec = format!("{c}:<class>:{i}");
                            let hit = self
                                .annotation_decl(&spec)
                                .map(|a| a.name == want || simple(&a.name) == simple(&want))
                                .unwrap_or(false);
                            if hit {
                                return Ok(Value::ClassRef(format!("@anno:{spec}")));
                            }
                        }
                        return Ok(Value::Null);
                    }
                    "getMethod" => {
                        let mname = match vals.first() {
                            Some(Value::Str(s)) => s.clone(),
                            _ => return Err("method name must be a string".to_string()),
                        };
                        let known = if self.classes.contains_key(&c) {
                            self.has_instance_method(&c, &mname)
                                || self.has_static_method(&c, &mname)
                        } else {
                            let full = self.resolve_class_name(env, &c);
                            java::has_method(env, &full, &mname)
                        };
                        if !known {
                            return Err(format!(
                                "java.lang.NoSuchMethodException: {c}.{mname}()"
                            ));
                        }
                        return Ok(Value::ClassRef(format!("@method:{c}:{mname}")));
                    }
                    "getDeclaredMethod" => {
                        let mname = match vals.first() {
                            Some(Value::Str(s)) => s.clone(),
                            _ => return Err("method name must be a string".to_string()),
                        };
                        let known = if self.classes.contains_key(&c) {
                            self.has_instance_method(&c, &mname)
                                || self.has_static_method(&c, &mname)
                        } else {
                            let full = self.resolve_class_name(env, &c);
                            java::has_method(env, &full, &mname)
                        };
                        if !known {
                            return Err(format!(
                                "java.lang.NoSuchMethodException: {c}.{mname}()"
                            ));
                        }
                        return Ok(Value::ClassRef(format!("@method:{c}:{mname}")));
                    }
                    "getDeclaredMethods" | "getMethods" => {
                        let list = match self.classes.get(&c) {
                            Some(info) => info
                                .def
                                .methods
                                .iter()
                                .map(|m| Value::ClassRef(format!("@method:{c}:{}", m.name)))
                                .collect(),
                            None => Vec::new(),
                        };
                        return Ok(Value::Array(ArrayVal::typed(list, "java.lang.reflect.Method")));
                    }
                    "getDeclaredFields" | "getFields" => {
                        let list = match self.classes.get(&c) {
                            Some(info) => {
                                let mut list: Vec<Value> = info
                                    .def
                                    .fields
                                    .iter()
                                    .map(|f| Value::ClassRef(format!("@field:{c}:{}", f.name)))
                                    .collect();
                                // 枚举常量在 Java 里是 public static final 字段。
                                list.extend(
                                    info.def
                                        .enum_consts
                                        .iter()
                                        .map(|e| Value::ClassRef(format!("@field:{c}:{}", e.name))),
                                );
                                list
                            }
                            None => Vec::new(),
                        };
                        return Ok(Value::Array(ArrayVal::typed(list, "java.lang.reflect.Field")));
                    }
                    "getDeclaredField" | "getField" => {
                        let fname = match vals.first() {
                            Some(Value::Str(s)) => s.clone(),
                            _ => return Err("field name must be a string".to_string()),
                        };
                        // Java：getDeclaredField 只看当前类；getField 沿继承链找 public 字段
                        // （脚本类没有访问修饰符，视为全部 public）。
                        let walk_supers = name == "getField";
                        let mut names: Vec<String> = Vec::new();
                        let mut cur = Some(c.clone());
                        let mut declaring: Option<String> = None;
                        while let Some(k) = cur {
                            let info = match self.classes.get(&k) {
                                Some(i) => i,
                                None => break,
                            };
                            names.extend(info.def.fields.iter().map(|f| f.name.clone()));
                            names.extend(info.def.enum_consts.iter().map(|e| e.name.clone()));
                            if info.def.fields.iter().any(|f| f.name == &*fname)
                                || info.def.enum_consts.iter().any(|e| e.name == &*fname)
                            {
                                declaring = Some(k.clone());
                                break;
                            }
                            if !walk_supers {
                                break;
                            }
                            cur = info.def.super_name.clone();
                        }
                        let owner = match declaring {
                            Some(o) => o,
                            None => {
                                // 消息里带上类名与可用字段，避免只看到 `NoSuchFieldException: OK`
                                // 这类与原值同名的消息而误判为读取成功。
                                return Err(format!(
                                    "java.lang.NoSuchFieldException: no field {fname} in {c} (available fields: {})",
                                    if names.is_empty() {
                                        "<none>".to_string()
                                    } else {
                                        names.join(", ")
                                    }
                                ));
                            }
                        };
                        return Ok(Value::ClassRef(format!("@field:{owner}:{fname}")));
                    }
                    "isInstance" => {
                        let arg = vals.first().cloned().unwrap_or(Value::Null);
                        return Ok(Value::Bool(self.instance_of(env, &arg, &c)));
                    }
                    "isAssignableFrom" => {
                        let src = match vals.first() {
                            Some(Value::ClassRef(s)) => s.clone(),
                            _ => return Ok(Value::Bool(false)),
                        };
                        if self.classes.contains_key(&c) || self.classes.contains_key(&src) {
                            return Ok(Value::Bool(self.script_is_a(&src, &c)));
                        }
                        let from = self.resolve_class_name(env, &src);
                        let to = self.resolve_class_name(env, &c);
                        return Ok(Value::Bool(
                            java::is_assignable(env, &from, &to).unwrap_or(from == to),
                        ));
                    }
                    "getSuperclass" => {
                        if let Some(info) = self.classes.get(&c) {
                            return Ok(match &info.def.super_name {
                                Some(s) => Value::ClassRef(s.clone()),
                                None => {
                                    if info.def.kind == ClassKind::Class {
                                        Value::ClassRef("java.lang.Object".to_string())
                                    } else {
                                        Value::Null
                                    }
                                }
                            });
                        }
                        let full = self.resolve_class_name(env, &c);
                        return Ok(match java::class_meta(env, &full) {
                            Some(meta) if meta.len() > 1 && !meta[1].is_empty() => {
                                Value::ClassRef(meta[1].clone())
                            }
                            _ => Value::Null,
                        });
                    }
                    "getInterfaces" => {
                        let script = self.classes.get(&c).map(|info| {
                            info.def
                                .interfaces
                                .iter()
                                .map(|i| Value::ClassRef(i.clone()))
                                .collect::<Vec<_>>()
                        });
                        let list = match script {
                            Some(v) => v,
                            None => {
                                let full = self.resolve_class_name(env, &c);
                                java::class_meta(env, &full)
                                    .map(|m| m.into_iter().skip(2).map(Value::ClassRef).collect())
                                    .unwrap_or_default()
                            }
                        };
                        return Ok(Value::Array(ArrayVal::typed(list, "java.lang.Class")));
                    }
                    "getModifiers" => {
                        let script = self.classes.get(&c).map(|info| {
                            let mut m = 0x1; // PUBLIC
                            if info.def.kind == ClassKind::Interface {
                                m |= 0x200;
                            } else if info.def.kind == ClassKind::Enum {
                                m |= 0x4000;
                            }
                            m
                        });
                        if let Some(v) = script {
                            return Ok(Value::Int(v));
                        }
                        let full = self.resolve_class_name(env, &c);
                        return Ok(Value::Int(
                            java::class_meta(env, &full)
                                .and_then(|m| m.first().and_then(|s| s.parse::<i64>().ok()))
                                .unwrap_or(1),
                        ));
                    }
                    "cast" => {
                        let arg = vals.first().cloned().unwrap_or(Value::Null);
                        if self.instance_of(env, &arg, &c) {
                            return Ok(arg);
                        }
                        return Err(format!(
                            "java.lang.ClassCastException: cannot cast to {c}"
                        ));
                    }
                    "newInstance" => return self.create_instance(env, &c, vals),
                    "getDeclaredConstructor" | "getConstructor" => {
                        return Ok(Value::ClassRef(format!("@ctor:{c}")));
                    }
                    _ => {}
                }
                if let Some(v) = self.call_static_script(env, &c, name, vals)? {
                    return Ok(v);
                }
                let full = self.resolve_class_name(env, &c);
                java::call_static(env, &full, name, vals)
            }
            // 脚本 lambda / 方法引用是**对象**（bsh 里是 `bsh.BshLambda`），不是可调用成员。
            // 以前这里直接 `call_value` 执行闭包体，于是 `r.getClass()` 实际跑了一遍 lambda、
            // 把闭包体的值（通常是 null）当成返回值——报告里「getClass() 返回 null，getName() NPE」
            // 就是这么来的。现在按 bsh 的语义只支持 Object 的四个方法，其余一律报没有该方法。
            Value::Lambda(c) => self.lambda_member(env, c, name, vals),
            Value::MethodRef(t, mr) => {
                let target = (**t).clone();
                let mr = mr.clone();
                self.method_ref_member(env, &target, &mr, name, vals)
            }
            Value::Null => Err(format!(
                "java.lang.NullPointerException: cannot invoke {name} on null"
            )),
            // 基本类型先装箱再调用 Java 方法（getClass / intValue 等）
            Value::Int(_) | Value::Byte(_) | Value::Short(_) | Value::Long(_) | Value::Float(_) | Value::Float32(_) | Value::Bool(_) => {
                java::invoke(env, base, name, vals)
            }
        }
    }

    /// 脚本 lambda 上的成员调用，语义对齐 bsh 的 `bsh.BshLambda`：
    /// 只认 Object 的四个方法，**绝不执行闭包体**。
    fn lambda_member(
        &mut self,
        env: &mut JNIEnv,
        c: &Rc<Closure>,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        match name {
            "toString" => Ok(Value::Str(lambda_text(c).into())),
            "getClass" => java::class_object(env, LAMBDA_MARKER_CLASS),
            "hashCode" => Ok(Value::Int((Rc::as_ptr(c) as usize as i64 as i32) as i64)),
            "equals" => Ok(Value::Bool(match vals.first() {
                Some(Value::Lambda(other)) => Rc::ptr_eq(c, other),
                _ => false,
            })),
            // 没有声明类型的 lambda（如 `list.get(0).getAsInt()`）：按方法名和参数个数
            // 找一个 SAM 对得上的接口，包成代理后再调用。
            _ => {
                let arity = c.params.len();
                // 脚本接口在 Java 侧没有实体，建不了代理，直接执行闭包。
                if self.script_iface_for_member(name, arity).is_some() {
                    return self.call_value(env, &Value::Lambda(c.clone()), vals);
                }
                match java::sam_interface_for(env, name, arity) {
                    Some(full) => {
                        let proxy = self
                            .proxy_for(env, &Value::Lambda(c.clone()), &full)
                            .ok_or_else(|| format!("cannot adapt lambda to {full}"))?;
                        java::invoke(env, &proxy, name, vals)
                    }
                    None => Err(method_not_found(env, LAMBDA_MARKER_CLASS, name, vals)),
                }
            }
        }
    }

    /// 脚本里定义的接口中，SAM 方法名和参数个数都匹配的那个。
    fn script_iface_for_member(&self, name: &str, arity: usize) -> Option<String> {
        self.classes
            .iter()
            .filter(|(_, info)| info.def.kind == ClassKind::Interface)
            .find(|(key, _)| {
                self.script_iface_sam(key, Some(arity))
                    .is_some_and(|m| m.name == name)
            })
            .map(|(key, _)| key.clone())
    }

    /// 方法引用同理（bsh 里也是一个对象，不是可调用成员）。
    fn method_ref_member(
        &mut self,
        env: &mut JNIEnv,
        target: &Value,
        ref_name: &str,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        match name {
            "toString" => Ok(Value::Str(format!("<method ref: {ref_name}>").into())),
            "getClass" => java::class_object(env, LAMBDA_MARKER_CLASS),
            "hashCode" => Ok(Value::Int(
                (target as *const Value as usize as i64 as i32) as i64,
            )),
            "equals" => Ok(Value::Bool(match vals.first() {
                Some(Value::MethodRef(t, n)) => n == ref_name && eq_values(&mut *env, target, t),
                _ => false,
            })),
            _ => Err(method_not_found(env, LAMBDA_MARKER_CLASS, name, vals)),
        }
    }

    /// 值转文本。字符串本身直接借用，不拷贝（拼接、print 的参数多为字符串）。
    fn stringify<'v>(&mut self, env: &mut JNIEnv, v: &'v Value) -> Cow<'v, str> {
        match v {
            Value::Str(s) => Cow::Borrowed(s),
            Value::ScriptObj(rc) => {
                let rc = rc.clone();
                Cow::Owned(self.instance_string(env, &rc))
            }
            other => Cow::Owned(display(env, other)),
        }
    }

    /// 变量的声明类型（按赋值时的同一套查找顺序）。
    /// 在栈上帧里找 Var 目标：返回（帧 Rc, 当前值, 声明类型）。
    /// 只查 `scopes[floor..]`，查找顺序与赋值路径一致（内层优先）；
    /// 找不到（实例字段、外层脚本变量、未声明）返回 None，调用方走通用路径。
    /// 声明类型供 OpAssign 的隐式窄化使用（与通用路径的 `var_declared_type` 同源）。
    fn var_slot_value(
        &self,
        name: &str,
    ) -> Option<(Rc<RefCell<ScopeMap>>, Value, Option<TypeRef>)> {
        let floor = self
            .scope_floors
            .last()
            .copied()
            .unwrap_or(0)
            .min(self.scopes.len());
        for idx in (floor..self.scopes.len()).rev() {
            let frame = self.scopes[idx].clone();
            let hit = {
                let b = frame.borrow();
                b.get(name).cloned().map(|v| {
                    let ty = b.declared_type(name).cloned();
                    (v, ty)
                })
            };
            if let Some((v, ty)) = hit {
                return Some((frame, v, ty));
            }
        }
        None
    }

    fn var_declared_type(&self, name: &str) -> Option<TypeRef> {
        let floor = self
            .scope_floors
            .last()
            .copied()
            .unwrap_or(0)
            .min(self.scopes.len());
        let outer = self.outer_floor(floor);
        self.scopes[floor..]
            .iter()
            .rev()
            .chain(self.scopes[..outer].iter().rev())
            .find_map(|s| s.borrow().declared_type(name).cloned())
    }

    /// 按声明类型收口后写回某个作用域变量；该作用域没有这个变量时返回 None。
    fn assign_in_scope(
        &mut self,
        env: &mut JNIEnv,
        idx: usize,
        name: &str,
        val: &Value,
    ) -> Result<Option<Value>, String> {
        // 收口（coerce_decl_java）可能重入解释器访问作用域，所以这里不能一直持有借用；
        // 存在性与类型合并成一次借用，写入再借用一次。
        let ty = {
            let scope = self.scopes[idx].borrow();
            if !scope.contains(name) {
                return Ok(None);
            }
            scope.declared_type(name).cloned()
        };
        let v = match ty {
            Some(t) => self.coerce_decl_java(env, &t, val.clone())?,
            None => val.clone(),
        };
        self.scopes[idx].borrow_mut().set(name, v.clone());
        Ok(Some(v))
    }

    /// 下标读取：eval 的 `a[i]` 与 OpAssign 的缓存读取共用一条路径。
    fn read_index(
        &mut self,
        env: &mut JNIEnv,
        base: &Value,
        i: &Value,
        n: i64,
    ) -> Result<Value, String> {
        match base {
            Value::Array(items) => {
                let items = items.borrow();
                if n < 0 || n as usize >= items.len() {
                    return Err(format!(
                        "java.lang.ArrayIndexOutOfBoundsException: Index {} out of bounds for length {}",
                        n,
                        items.len()
                    ));
                }
                Ok(items[n as usize].clone())
            }
            // 负索引与越界同样报错，对齐 Java（旧实现把负索引夹成 0，静默返回首字符）。
            Value::Str(s) => {
                // Java 字符串按 UTF-16 索引，emoji 占两个位置，不能按码点数。
                let len = str_len(s);
                if n < 0 || n as usize >= len {
                    return Err(format!(
                        "java.lang.StringIndexOutOfBoundsException: Index {} out of bounds for length {}",
                        n, len
                    ));
                }
                Ok(Value::Char(str_unit_at(s, n as usize).unwrap()))
            }
            Value::Obj(_) if java::is_java_array(env, base) => java::java_array_get(env, base, n),
            Value::Obj(_) => java::invoke(env, base, "get", &[i.clone()]),
            other => Err(format!("{} does not support indexed access", type_name(other))),
        }
    }

    /// 求出赋值目标的运行时子表达式（base/下标/receiver），供 Java 求值顺序使用。
    fn pre_eval_lvalue(&mut self, env: &mut JNIEnv, target: &Expr) -> Result<LvalParts, String> {
        match target {
            Expr::Index(obj, ie) => {
                let base = self.eval(env, obj)?;
                let i = self.eval(env, ie)?;
                let n =
                    as_int(&i).ok_or_else(|| "array index must be an integer".to_string())?;
                Ok(LvalParts::Index(base, n))
            }
            // `super.x` 的 receiver 不是普通表达式，留给 assign 分支特判。
            Expr::Member(obj, _) if !matches!(obj.as_ref(), Expr::Super) => {
                // `Foo.bar += 1` 这类静态访问的 base 不是表达式，没有可预先求值的东西。
                if dotted_path(obj).is_some_and(|p| self.lookup_opt(dotted_head(&p)).is_none()) {
                    return Ok(LvalParts::None);
                }
                Ok(LvalParts::Recv(self.eval(env, obj)?))
            }
            _ => Ok(LvalParts::None),
        }
    }

    /// 用预先求好的 base / 下标读取左值的当前值（没有子表达式时直接求值）。
    fn read_lvalue(
        &mut self,
        env: &mut JNIEnv,
        target: &Expr,
        parts: &LvalParts,
    ) -> Result<Value, String> {
        match parts {
            LvalParts::Index(base, n) => self.read_index(env, base, &Value::Int(*n), *n),
            LvalParts::Recv(recv) => match target {
                Expr::Member(_, name) => self.member_of(env, recv.clone(), name),
                _ => Err("invalid assignment target".to_string()),
            },
            LvalParts::None => self.eval(env, target),
        }
    }

    /// 赋值（自动按 Java 顺序先求左值子表达式）：返回实际写入的值。
    fn assign(&mut self, env: &mut JNIEnv, target: &Expr, val: Value) -> Result<Value, String> {
        let parts = self.pre_eval_lvalue(env, target)?;
        self.assign_with(env, target, val, parts)
    }

    /// 赋值（子表达式已由调用方求好）：返回实际写入的值（按声明类型收口之后的）。
    fn assign_with(
        &mut self,
        env: &mut JNIEnv,
        target: &Expr,
        val: Value,
        parts: LvalParts,
    ) -> Result<Value, String> {
        match target {
            Expr::Var(name) => {
                let floor = self
                    .scope_floors
                    .last()
                    .copied()
                    .unwrap_or(0)
                    .min(self.scopes.len());
                // 当前函数帧内的局部变量优先。
                for idx in (floor..self.scopes.len()).rev() {
                    if let Some(v) = self.assign_in_scope(env, idx, name, &val)? {
                        return Ok(v);
                    }
                }
                // 字段赋值：沿 `__outer` 链找最近的一个声明了该字段的实例
                // （嵌套匿名类给外围匿名类的字段赋值时依赖这条链）。
                let mut cur = match self.this_stack.last() {
                    Some(Value::ScriptObj(rc)) => Some(rc.clone()),
                    _ => None,
                };
                while let Some(rc) = cur {
                    let (cls, has, outer) = {
                        let b = rc.borrow();
                        (
                            b.class.clone(),
                            b.fields.contains_key(name),
                            match b.fields.get("__outer") {
                                Some(Value::ScriptObj(o)) => Some(o.clone()),
                                _ => None,
                            },
                        )
                    };
                    if has {
                        let fty = self.instance_field_type(&cls, name);
                        let v = match fty {
                            Some(t) => self.coerce_decl_java(env, &t, val)?,
                            None => val,
                        };
                        rc.borrow_mut().fields.insert(name.clone(), v.clone());
                        return Ok(v);
                    }
                    cur = outer;
                }
                // 实例字段之后才考虑外层脚本变量（Java 语义：字段遮蔽全局）。
                // 与 lookup_opt 一致：只到脚本顶层，不写调用方函数帧里的变量。
                for idx in (0..self.outer_floor(floor)).rev() {
                    if let Some(v) = self.assign_in_scope(env, idx, name, &val)? {
                        return Ok(v);
                    }
                }
                if !self.class_stack.is_empty() {
                    let chain = self.class_stack.clone();
                    for cls in chain.iter().rev() {
                        for c in enclosing_classes(cls) {
                            if let Some(t) = self.static_field_type(&c, name) {
                                if self.set_static(&c, name, val.clone()) {
                                    return Ok(coerce_decl(&t, val));
                                }
                            } else if self.set_static(&c, name, val.clone()) {
                                return Ok(val);
                            }
                        }
                    }
                }
                self.declare_last(name, val.clone());
                Ok(val)
            }
            Expr::Index(obj, idx) => {
                let (base, n) = match parts {
                    LvalParts::Index(b, n) => (b, n),
                    _ => {
                        let b = self.eval(env, obj)?;
                        let i = self.eval(env, idx)?;
                        (
                            b,
                            as_int(&i)
                                .ok_or_else(|| "array index must be an integer".to_string())?,
                        )
                    }
                };
                match &base {
                    Value::Array(items) => {
                        // 数组协变：存入的元素必须能赋给创建时声明的组件类型。
                        if !matches!(val, Value::Null) {
                            if let Some(elem) = items.elem_type() {
                                if !self.instance_of(env, &val, &elem) {
                                    return Err(format!(
                                        "java.lang.ArrayStoreException: {}",
                                        value_class_name(env, &val)
                                    ));
                                }
                            }
                        }
                        let mut items = items.borrow_mut();
                        if n < 0 || n as usize >= items.len() {
                            return Err(format!(
                                "java.lang.ArrayIndexOutOfBoundsException: Index {} out of bounds for length {}",
                                n,
                                items.len()
                            ));
                        }
                        items[n as usize] = val.clone();
                        Ok(val)
                    }
                    // 没展开的 Java 数组直接写回 Java 侧。
                    Value::Obj(_) if java::is_java_array(env, &base) => {
                        java::java_array_set(env, &base, n, &val)?;
                        Ok(val)
                    }
                    other => Err(format!("{} does not support indexed assignment", type_name(other))),
                }
            }
            Expr::Member(obj, name) => {
                if matches!(obj.as_ref(), Expr::Super) {
                    let this_rc = match self.this_stack.last() {
                        // 顶层 `this` 是脚本对象，没有 super 语义。
                        Some(Value::ScriptObj(rc)) if rc.borrow().class != SCRIPT_THIS => {
                            Some(rc.clone())
                        }
                        _ => None,
                    };
                    if let Some(rc) = this_rc {
                        let cls = rc.borrow().class.clone();
                        let v = match self.instance_field_type(&cls, name) {
                            Some(t) => coerce_decl(&t, val),
                            None => val,
                        };
                        rc.borrow_mut().fields.insert(name.clone(), v.clone());
                        return Ok(v);
                    }
                    return Err("super can only be assigned in instance members".to_string());
                }
                let explicit = match obj.as_ref() {
                    Expr::Var(cls) => Some(cls.clone()),
                    _ => None,
                };
                if let Some(cls) = explicit {
                    if self.lookup_opt(&cls).is_none() {
                        if let Some(key) = self.script_class_name(&cls) {
                            if !self.set_static(&key, name, val.clone()) {
                                self.put_static(&key, name, val.clone());
                            }
                            return Ok(val);
                        }
                        let full = self.resolve_class_name(env, &cls);
                        if self.is_class(env, &full) {
                            java::set_static_field(env, &full, name, &val)?;
                            return Ok(val);
                        }
                    }
                }
                let base = match parts {
                    LvalParts::Recv(v) => v,
                    _ => self.eval(env, obj)?,
                };
                match &base {
                    Value::ScriptObj(rc) => {
                        let rc = rc.clone();
                        let cls = rc.borrow().class.clone();
                        // 顶层 `this.x = v`：写回顶层变量。
                        if cls == SCRIPT_THIS {
                            return Ok(self.global_set(name, val));
                        }
                        // 脚本字段未声明时回落到父类字段（匿名继承 Java 类的实例）。
                        if !rc.borrow().fields.contains_key(name) {
                            if let Some(h) = rc.borrow().java_handle.clone() {
                                java::set_field(env, &Value::Obj(h.into()), name, &val)?;
                                return Ok(val);
                            }
                        }
                        let v = match self.instance_field_type(&cls, name) {
                            Some(t) => coerce_decl(&t, val),
                            None => val,
                        };
                        rc.borrow_mut().fields.insert(name.clone(), v.clone());
                        Ok(v)
                    }
                    Value::ClassRef(c) => {
                        let c = c.clone();
                        if let Some(key) = self.script_class_name(&c) {
                            if !self.set_static(&key, name, val.clone()) {
                                self.put_static(&key, name, val.clone());
                            }
                            Ok(val)
                        } else {
                            let full = self.resolve_class_name(env, &c);
                            java::set_static_field(env, &full, name, &val)?;
                            Ok(val)
                        }
                    }
                    Value::Obj(_) => {
                        java::set_field(env, &base, name, &val)?;
                        Ok(val)
                    }
                    other => Err(format!("cannot assign a field on {}", type_name(other))),
                }
            }
            _ => Err("illegal assignment target".to_string()),
        }
    }

    fn binary(
        &mut self,
        env: &mut JNIEnv,
        op: BinOp,
        l: &Value,
        r: &Value,
    ) -> Result<Value, String> {
        match op {
            BinOp::Add if matches!(l, Value::Str(_)) || matches!(r, Value::Str(_)) => {
                // `s + ""` / `"" + s`：直接复用非空一侧的字符串，不拷贝。
                if let (Value::Str(a), Value::Str(b)) = (l, r) {
                    if b.is_empty() {
                        return Ok(Value::Str(a.clone()));
                    }
                    if a.is_empty() {
                        return Ok(Value::Str(b.clone()));
                    }
                }
                let a = self.stringify(env, l);
                let b = self.stringify(env, r);
                Ok(Value::Str(concat_str(&a, &b).into()))
            }
            BinOp::Eq => Ok(Value::Bool(eq_values(&mut *env, l, r))),
            BinOp::Ne => Ok(Value::Bool(!eq_values(&mut *env, l, r))),
            BinOp::And => Ok(Value::Bool(l.truthy() && r.truthy())),
            BinOp::Or => Ok(Value::Bool(l.truthy() || r.truthy())),
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                if let (Value::Str(a), Value::Str(b)) = (l, r) {
                    // Java 的 String 关系运算按 UTF-16 码元逐个比较。Rust 的 `str` 比较
                    // 按码点（即 UTF-8 字节序），增补平面字符与 U+E000..U+FFFF 之间
                    // 先后相反，所以转成码元序列再比较。
                    let ord = str_units(a).cmp(&str_units(b));
                    let ok = match op {
                        BinOp::Lt => ord.is_lt(),
                        BinOp::Gt => ord.is_gt(),
                        BinOp::Le => ord.is_le(),
                        _ => ord.is_ge(),
                    };
                    return Ok(Value::Bool(ok));
                }
                if let (Some(a), Some(b)) = (int_operand(l), int_operand(r)) {
                    return Ok(Value::Bool(match op {
                        BinOp::Lt => a < b,
                        BinOp::Gt => a > b,
                        BinOp::Le => a <= b,
                        _ => a >= b,
                    }));
                }
                let (a, b) = match (as_f64(l), as_f64(r)) {
                    (Some(a), Some(b)) => (a, b),
                    _ => {
                        return Err(format!(
                            "{} and {} cannot be compared",
                            type_name(l),
                            type_name(r)
                        ))
                    }
                };
                Ok(Value::Bool(match op {
                    BinOp::Lt => a < b,
                    BinOp::Gt => a > b,
                    BinOp::Le => a <= b,
                    _ => a >= b,
                }))
            }
            _ => self.arith(op, l, r),
        }
    }

    fn arith(&mut self, op: BinOp, l: &Value, r: &Value) -> Result<Value, String> {
        // Java 的布尔 `&` / `|` / `^` 是不短路的逻辑运算，两侧都要求值。
        if let (Value::Bool(a), Value::Bool(b)) = (l, r) {
            return match op {
                BinOp::BitAnd => Ok(Value::Bool(*a && *b)),
                BinOp::BitOr => Ok(Value::Bool(*a || *b)),
                BinOp::BitXor => Ok(Value::Bool(*a != *b)),
                _ => Err(format!(
                    "operator {} does not support boolean operands",
                    op_name(op)
                )),
            };
        }
        if let (Some(a), Some(b)) = (int_operand(l), int_operand(r)) {
            // Java 二元数值提升：任一操作数为 long 时结果也是 long。
            // int 运算按 32 位补码环绕，与 JLS 一致（`Integer.MAX_VALUE + 1` 得 MIN_VALUE）。
            let long = is_long(l) || is_long(r);
            let num = |n: i64| if long { Value::Long(n) } else { Value::Int(n as i32 as i64) };
            return match op {
                BinOp::Sub => Ok(num(a.wrapping_sub(b))),
                BinOp::Mul => Ok(num(a.wrapping_mul(b))),
                BinOp::Div => {
                    if b == 0 {
                        Err("java.lang.ArithmeticException: / by zero".to_string())
                    } else {
                        Ok(num(a.wrapping_div(b)))
                    }
                }
                BinOp::Mod => {
                    if b == 0 {
                        Err("java.lang.ArithmeticException: / by zero".to_string())
                    } else {
                        Ok(num(a.wrapping_rem(b)))
                    }
                }
                BinOp::BitAnd => Ok(num(a & b)),
                BinOp::BitOr => Ok(num(a | b)),
                BinOp::BitXor => Ok(num(a ^ b)),
                // 移位量按位宽取模：int 用低 5 位，long 用低 6 位。
                BinOp::Shl => Ok(num(a.wrapping_shl((b as u32) & if long { 63 } else { 31 }))),
                BinOp::Shr => Ok(num(a >> ((b as u32) & if long { 63 } else { 31 }))),
                BinOp::ShrU => Ok(if long {
                    Value::Long(((a as u64) >> ((b as u32) & 63)) as i64)
                } else {
                    // int 的 `>>>` 只在 32 位内零扩展：`-1 >>> 28` 是 15，不是 64 位的巨大数。
                    Value::Int((((a as u32) >> ((b as u32) & 31)) as i32) as i64)
                }),
                _ => Ok(num(a.wrapping_add(b))),
            };
        }
        // Java 二元数值提升：只要有一侧是 double 就按 double 算，否则两侧都是
        // float/int 时按 float 算（`1.0f + 1` 是 float，`1.0f + 1.0` 是 double）。
        let is_double = matches!(l, Value::Float(_)) || matches!(r, Value::Float(_));
        if is_double {
            let (a, b) = match (as_f64(l), as_f64(r)) {
                (Some(a), Some(b)) => (a, b),
                _ => {
                    return Err(format!(
                        "operator {} does not support {} and {}",
                        op_name(op),
                        type_name(l),
                        type_name(r)
                    ))
                }
            };
            return Ok(Value::Float(match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => a / b,
                BinOp::Mod => a % b,
                _ => return Err(format!("{} does not support floating-point operands", op_name(op))),
            }));
        }
        // 至少一侧是 float32 且没有 double：结果按 f32 计算，与 Java 一致。
        let (a, b) = match (as_f32(l), as_f32(r)) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                return Err(format!(
                    "operator {} does not support {} and {}",
                    op_name(op),
                    type_name(l),
                    type_name(r)
                ))
            }
        };
        Ok(Value::Float32(match op {
            BinOp::Add => a + b,
            BinOp::Sub => a - b,
            BinOp::Mul => a * b,
            BinOp::Div => a / b,
            BinOp::Mod => a % b,
            _ => return Err(format!("{} does not support floating-point operands", op_name(op))),
        }))
    }

    fn output(
        &mut self,
        env: &mut JNIEnv,
        args: &[Expr],
        newline: bool,
        err: bool,
    ) -> Result<Value, String> {
        let mut text = String::new();
        for a in args {
            let v = self.eval(env, a)?;
            text.push_str(&self.stringify(env, &v));
        }
        if newline {
            text.push('\n');
        }
        if err {
            // stderr 很少用，且要保持与 stdout 的先后顺序：先冲掉缓冲。
            self.flush_out(env);
            java::host_call(env, &self.host, "onError", &text);
            java::clear_pending(env);
        } else {
            self.pending_out.push_str(&text);
            if self.pending_out.len() >= OUT_FLUSH_BYTES
                || self.last_flush.elapsed() >= OUT_FLUSH_INTERVAL
            {
                self.flush_out(env);
            }
        }
        Ok(Value::Null)
    }

    /// 把攒下的标准输出一次性送进宿主：循环里打印 N 行只跨一次 JNI。
    fn flush_out(&mut self, env: &mut JNIEnv) {
        if self.pending_out.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.pending_out);
        self.last_flush = std::time::Instant::now();
        java::host_call(env, &self.host, "onOutput", &text);
        java::clear_pending(env);
    }

    fn cast_value(
        &mut self,
        env: &mut JNIEnv,
        ty: &str,
        v: Value,
    ) -> Result<Value, String> {
        // Java 允许把 null 强转为任意引用类型：`(List) null` 的结果就是 null。
        // 只有基本类型才需要走后面的拆箱/转换逻辑。
        if matches!(v, Value::Null)
            && !matches!(
                ty,
                "long" | "int" | "short" | "byte" | "float" | "double" | "boolean" | "char"
            )
        {
            return Ok(Value::Null);
        }
        match ty {
            "long" => {
                let n = match &v {
                    Value::Str(s) => s
                        .trim()
                        .parse::<i64>()
                        .or_else(|_| s.trim().parse::<f64>().map(|f| f as i64))
                        .map_err(|_| format!("java.lang.NumberFormatException: {s}"))?,
                    other => as_int(other)
                        .ok_or_else(|| format!("Cannot cast {} to {ty}", type_name(other)))?,
                };
                Ok(Value::Long(n))
            }
            "int" | "short" | "byte" => {
                let n = match &v {
                    Value::Str(s) => s
                        .trim()
                        .parse::<i64>()
                        .or_else(|_| s.trim().parse::<f64>().map(|f| f as i64))
                        .map_err(|_| format!("java.lang.NumberFormatException: {s}"))?,
                    other => as_int(other)
                        .ok_or_else(|| format!("Cannot cast {} to {ty}", type_name(other)))?,
                };
                // 浮点强转按目标宽度饱和：Java 的 `(int) 1e20` 得 Integer.MAX_VALUE，
                // 不能先取成 long 再截断（那样会绕成 -1）。
                let n = match &v {
                    Value::Float(f) => *f as i32 as i64,
                    Value::Float32(f) => *f as f64 as i32 as i64,
                    _ => n,
                };
                // Java 强转按目标宽度截断：`(byte)300 == 44`。
                let n = match ty {
                    "byte" => (n as i8) as i64,
                    "short" => (n as i16) as i64,
                    "int" => (n as i32) as i64,
                    _ => n,
                };
                Ok(match ty {
                    "byte" => Value::Byte(n),
                    "short" => Value::Short(n),
                    _ => Value::Int(n),
                })
            }
            "float" => {
                let f = match &v {
                    Value::Str(s) => s
                        .trim()
                        .parse::<f32>()
                        .map_err(|_| format!("java.lang.NumberFormatException: {s}"))?,
                    other => as_f32(other)
                        .ok_or_else(|| format!("Cannot cast {} to {ty}", type_name(other)))?,
                };
                Ok(Value::Float32(f))
            }
            "double" => {
                let f = match &v {
                    Value::Str(s) => s
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("java.lang.NumberFormatException: {s}"))?,
                    other => as_f64(other)
                        .ok_or_else(|| format!("Cannot cast {} to {ty}", type_name(other)))?,
                };
                Ok(Value::Float(f))
            }
            "boolean" => Ok(Value::Bool(v.truthy())),
            "char" => match &v {
                Value::Char(c) => Ok(Value::Char(*c)),
                other => {
                    let n = as_int(other)
                        .ok_or_else(|| format!("Cannot cast {} to char", type_name(other)))?;
                    // char 是无符号 16 位，越界按低位截断；代理项范围同样合法。
                    Ok(Value::Char(n as u16))
                }
            },
            "String" | "java.lang.String" => Ok(Value::Str(self.stringify(env, &v).into())),
            // 对标 bsh：cast 到函数式接口就是转成真实实现（`BshLambda.convertTo`）。
            // 参数个数对不上、或目标根本不是函数式接口时，按 Java 语义抛 ClassCastException。
            _ if matches!(v, Value::Lambda(_) | Value::MethodRef(_, _)) => {
                // 脚本层 interface：按脚本对象的 SAM 绑定处理，不查 Java Class。
                if let Some(key) = self.script_class_name(ty) {
                    if self.classes.get(&key).map(|i| i.def.kind) == Some(ClassKind::Interface) {
                        return self.lambda_to_script_interface(&v, &key);
                    }
                }
                let full = self.resolve_class_name(env, ty);
                let arity = java::functional_arity(env, &full);
                let fits = match &v {
                    Value::Lambda(c) => arity >= 0 && arity as usize == c.params.len(),
                    // 方法引用没有形参表，只能以「目标是函数式接口」为准。
                    _ => arity >= 0,
                };
                if fits {
                    if let Some(proxy) = self.proxy_for(env, &v, &full) {
                        return Ok(proxy);
                    }
                }
                let shown = self.display_type_name(env, &full);
                Err(format!(
                    "java.lang.ClassCastException: Cannot cast {} to {shown}",
                    type_name(&v)
                ))
            }
            _ if ty.ends_with("[]") => match v {
                Value::Array(_) => Ok(v),
                other => Err(format!(
                    "java.lang.ClassCastException: Cannot cast {} to {ty}",
                    type_name(&other)
                )),
            },
            _ => {
                if let Some(key) = self.script_class_name(ty) {
                    let ok = match &v {
                        Value::ScriptObj(rc) => {
                            let cls = rc.borrow().class.clone();
                            self.script_is_a(&cls, &key)
                        }
                        _ => false,
                    };
                    if ok {
                        Ok(v)
                    } else {
                        Err(format!(
                            "java.lang.ClassCastException: Cannot cast {} to {ty}",
                            type_name(&v)
                        ))
                    }
                } else {
                    let full = self.resolve_class_name(env, ty);
                    if java::is_instance(env, &v, &full) {
                        Ok(v)
                    } else {
                        Err(format!(
                            "java.lang.ClassCastException: Cannot cast {} to {ty}",
                            type_name(&v)
                        ))
                    }
                }
            }
        }
    }

    fn string_method(
        &mut self,
        env: &mut JNIEnv,
        s: &str,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        match name {
            // 字符串的长度、下标、子串一律按 UTF-16 码元计算（与 Java 一致）。
            "length" => Ok(Value::Int(str_len(s) as i64)),
            "isEmpty" => Ok(Value::Bool(s.is_empty())),
            "toString" => Ok(Value::Str(s.to_string().into())),
            "toUpperCase" => Ok(Value::Str(s.to_uppercase().into())),
            "toLowerCase" => Ok(Value::Str(s.to_lowercase().into())),
            // Java 的 `trim` 只去掉不大于 U+0020 的控制字符（不动全角空格、NBSP 等），
            // 按 Unicode 空白去的是 Java 11 的 `strip`。
            "trim" => Ok(Value::Str(s.trim_matches(|c: char| c <= '\u{20}').to_string().into())),
            "strip" => Ok(Value::Str(s.trim().to_string().into())),
            "charAt" => {
                let i = arg_i64(vals, 0, "String.charAt")?;
                match str_unit_at(s, i.max(0) as usize) {
                    Some(u) if i >= 0 => Ok(Value::Char(u)),
                    _ => Err(format!(
                        "java.lang.StringIndexOutOfBoundsException: String index out of range: {i}"
                    )),
                }
            }
            "toCharArray" => {
                let chars: Vec<Value> = str_units(s).into_iter().map(Value::Char).collect();
                Ok(Value::Array(ArrayVal::typed(chars, "char")))
            }
            "substring" => {
                let units = str_units(s);
                let len = units.len() as i64;
                let start = arg_i64(vals, 0, "String.substring")?;
                let end = if vals.len() > 1 {
                    arg_i64(vals, 1, "String.substring")?
                } else {
                    len
                };
                // 与 Java 一致：负索引、end 超出长度、end < start 都抛
                // StringIndexOutOfBoundsException，不能静默夹取（会掩盖调用方 bug）。
                if start < 0 || end < start || end > len {
                    return Err(format!(
                        "java.lang.StringIndexOutOfBoundsException: begin {start}, end {end}, length {len}"
                    ));
                }
                // 截断位置落在代理对中间时得到孤立的半个代理项，按内部表示存成标记码点。
                Ok(Value::Str(
                    encode_units(&units[start as usize..end as usize]).into(),
                ))
            }
            "indexOf" => {
                let needle = arg_str(env, vals, 0, "String.indexOf")?;
                let from = if vals.len() > 1 {
                    arg_i64(vals, 1, "String.indexOf")?
                } else {
                    0
                };
                let units = str_units(s);
                // 与 Java 一致：fromIndex 为负按 0 处理；超过长度时只有空串能命中，
                // 此时返回 length，其余返回 -1。这里 clamp 是有意为之，Java 也不抛异常。
                let from = from.clamp(0, units.len() as i64) as usize;
                let needle_units = str_units(&needle);
                let hay = &units[from..];
                let hit = if needle_units.is_empty() {
                    Some(0)
                } else {
                    hay.windows(needle_units.len()).position(|w| w == needle_units)
                };
                Ok(Value::Int(match hit {
                    Some(k) => (from + k) as i64,
                    None => -1,
                }))
            }
            "lastIndexOf" => {
                let needle = arg_str(env, vals, 0, "String.lastIndexOf")?;
                let units = str_units(s);
                let from = if vals.len() > 1 {
                    arg_i64(vals, 1, "String.lastIndexOf")?
                } else {
                    units.len() as i64
                };
                // 与 Java 一致：fromIndex 为负直接返回 -1；起点取 min(fromIndex, length - needleLen)，
                // 空串在 fromIndex 超过长度时返回 length。
                if from < 0 {
                    return Ok(Value::Int(-1));
                }
                let needle_units = str_units(&needle);
                let n = needle_units.len();
                let mut i = units.len() as i64 - n as i64;
                if from < i {
                    i = from;
                }
                while i >= 0 {
                    let start = i as usize;
                    if units[start..start + n] == needle_units[..] {
                        return Ok(Value::Int(i));
                    }
                    i -= 1;
                }
                Ok(Value::Int(-1))
            }
            "contains" => Ok(Value::Bool(s.contains(&arg_str(env, vals, 0, "String.contains")?))),
            "startsWith" => {
                Ok(Value::Bool(s.starts_with(&arg_str(env, vals, 0, "String.startsWith")?)))
            }
            "endsWith" => Ok(Value::Bool(
                s.ends_with(&arg_str(env, vals, 0, "String.endsWith")?),
            )),
            // `replace` 是字面量替换；正则版本 `replaceAll`/`replaceFirst`
            // 交给 Java 的 java.util.regex，保证捕获组、命名组、前瞻等语义一致。
            "replace" => {
                let a = arg_str(env, vals, 0, "String.replace")?;
                let b = arg_str(env, vals, 1, "String.replace")?;
                Ok(Value::Str(s.replace(a.as_str(), b.as_str()).into()))
            }
            "equals" => Ok(Value::Bool(match vals.first() {
                Some(Value::Str(o)) => s == &**o,
                _ => false,
            })),
            // 与 `String.equalsIgnoreCase` 一致：逐字符比较，单字符的大小写映射
            // 非字母（或映射后不止一个字符）时保持原样，所以非 ASCII 字母也能相等。
            "equalsIgnoreCase" => {
                let same = java_case_key;
                Ok(Value::Bool(match vals.first() {
                    Some(Value::Str(o)) => {
                        s.chars().count() == o.chars().count()
                            && s.chars().zip(o.chars()).all(|(a, b)| same(a) == same(b))
                    }
                    _ => false,
                }))
            }
            "compareTo" => {
                // `String.compareTo` 返回首个不同位置的 UTF-16 码元差，没有不同位置时返回长度差。
                let o = arg_str(env, vals, 0, "String.compareTo")?;
                let a = str_units(s);
                let b = str_units(&o);
                let diff = a
                    .iter()
                    .zip(b.iter())
                    .find_map(|(x, y)| if x == y { None } else { Some(*x as i64 - *y as i64) });
                Ok(Value::Int(diff.unwrap_or(a.len() as i64 - b.len() as i64)))
            }
            "concat" => Ok(Value::Str(
                concat_str(s, &arg_str(env, vals, 0, "String.concat")?).into(),
            )),
            _ => java::invoke(env, &Value::Str(s.to_string().into()), name, vals),
        }
    }

    fn char_method(
        &mut self,
        env: &mut JNIEnv,
        c: u16,
        name: &str,
        vals: &[Value],
    ) -> Result<Value, String> {
        match name {
            "toString" => Ok(Value::Str(char_text(c).into())),
            "charValue" => Ok(Value::Char(c)),
            "equals" => Ok(Value::Bool(match vals.first() {
                Some(Value::Char(o)) => *o == c,
                _ => false,
            })),
            "compareTo" => {
                // 对标 `Character.compareTo(Character)`：只接受字符，Int 不会像 Java 那样
                // 自动转成 Character（`'a'.compareTo(1)` 在 Java 里根本编译不过）。
                let other = match vals.first() {
                    Some(Value::Char(o)) => *o as i64,
                    _ => {
                        return Err(
                            "Character.compareTo requires a Character argument".to_string()
                        )
                    }
                };
                Ok(Value::Int(c as i64 - other))
            }
            _ => java::invoke(env, &Value::Char(c), name, vals),
        }
    }
}
