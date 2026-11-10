//! 泛型类型检查：解析完成后、执行之前运行。
//!
//! 只对可确定的信息报错：脚本中声明的泛型类型、Java 反射得到的泛型签名，
//! 以及类型参数的边界与数量。无法推断的表达式保持动态语义，不报错。

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use jni::JNIEnv;

use crate::ast::*;
use crate::java;

/// 在脚本执行前做统一检查，发现错误直接阻断。
pub fn check(env: &mut JNIEnv, stmts: &[Stmt]) -> Result<(), String> {
    let mut ctx = Ctx::new(env, stmts);
    ctx.run(stmts)
}

/// 把类定义（含嵌套类型）注册进类表，嵌套类型用 `Outer$Inner` 作为限定名。
fn register_class(classes: &mut HashMap<String, ClassDef>, def: &ClassDef, outer: Option<&str>) {
    let key = match outer {
        Some(o) => format!("{o}${}", def.name),
        None => def.name.clone(),
    };
    classes.insert(key.clone(), def.clone());
    // 简单名只在没有同名顶层类时登记，保证隐式优先使用当前上下文。
    if !classes.contains_key(&def.name) {
        classes.insert(def.name.clone(), def.clone());
    }
    for n in &def.nested {
        register_class(classes, n, Some(&key));
    }
}

#[derive(Clone, Debug)]
enum Ty {
    Unknown,
    Null,
    Prim(String),
    Ref(TypeRef),
    Lambda,
}

#[derive(Clone, Debug)]
struct VarInfo {
    ty: TypeRef,
    /// 是否在所有可达路径上都已赋值（definite assignment）。
    assigned: bool,
}

struct Ctx<'a, 'local> {
    env: &'a mut JNIEnv<'local>,
    classes: HashMap<String, ClassDef>,
    funcs: HashMap<String, Vec<FuncDef>>,
    imports: HashMap<String, String>,
    wildcards: Vec<String>,
    /// 普通变量作用域。
    scopes: Vec<HashMap<String, VarInfo>>,
    /// 类型参数作用域（类、方法、函数）。
    type_scopes: Vec<Vec<TypeParamDecl>>,
    /// 当前 return 的期望类型。
    ret_stack: Vec<Option<TypeRef>>,
    /// 当前 this 的类型。
    this_stack: Vec<TypeRef>,
    /// Java 类型参数缓存；None 表示无法解析。
    java_cache: HashMap<String, Option<Vec<TypeParamDecl>>>,
}

impl<'a, 'local> Ctx<'a, 'local> {
    fn new(env: &'a mut JNIEnv<'local>, stmts: &[Stmt]) -> Self {
        let mut classes = HashMap::new();
        let mut funcs: HashMap<String, Vec<FuncDef>> = HashMap::new();
        let mut imports = HashMap::new();
        let mut wildcards = Vec::new();
        for s in stmts {
            match s {
                Stmt::Class(d) => {
                    register_class(&mut classes, d, None);
                }
                Stmt::Func(f) => {
                    // 顶层函数允许同名重载：按形参签名登记，同签名覆盖。
                    let list = funcs.entry(f.name.clone()).or_insert_with(Vec::new);
                    let same = list.iter().position(|x| {
                        x.varargs == f.varargs
                            && x.params.len() == f.params.len()
                            && x.params
                                .iter()
                                .zip(f.params.iter())
                                .all(|(a, b)| a.ty.raw == b.ty.raw && a.ty.dims == b.ty.dims)
                    });
                    match same {
                        Some(i) => list[i] = f.clone(),
                        None => list.push(f.clone()),
                    }
                }
                Stmt::Import { name, is_static } => {
                    if !is_static {
                        if let Some(pkg) = name.strip_suffix(".*") {
                            wildcards.push(pkg.to_string());
                        } else if let Some(simple) = name.rsplit('.').next() {
                            imports.insert(simple.to_string(), name.clone());
                        }
                    }
                }
                _ => {}
            }
        }
        Ctx {
            env,
            classes,
            funcs,
            imports,
            wildcards,
            scopes: vec![HashMap::new()],
            type_scopes: Vec::new(),
            ret_stack: Vec::new(),
            this_stack: Vec::new(),
            java_cache: HashMap::new(),
        }
    }

    fn run(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        for s in stmts {
            match s {
                Stmt::Class(d) => self.check_class(d)?,
                Stmt::Func(f) => self.check_func(f)?,
                _ => {}
            }
        }
        for s in stmts {
            match s {
                Stmt::Class(_) | Stmt::Func(_) | Stmt::Import { .. } => {}
                _ => self.check_stmt(s)?,
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ 作用域

    fn lookup_var(&self, name: &str) -> Option<TypeRef> {
        self.lookup_var_info(name).map(|i| i.ty.clone())
    }

    fn lookup_var_info(&self, name: &str) -> Option<&VarInfo> {
        for scope in self.scopes.iter().rev() {
            if let Some(t) = scope.get(name) {
                return Some(t);
            }
        }
        None
    }

    /// 声明一个已赋值的变量（参数、模式绑定、带初始化的声明等）。
    fn declare_var(&mut self, name: &str, ty: TypeRef) {
        self.declare_var_with(name, ty, true);
    }

    fn declare_var_with(&mut self, name: &str, ty: TypeRef, assigned: bool) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(
                name.to_string(),
                VarInfo {
                    ty,
                    assigned,
                },
            );
        }
    }

    fn mark_assigned(&mut self, name: &str) {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(info) = scope.get_mut(name) {
                info.assigned = true;
                return;
            }
        }
    }

    // ------------------------------------------------ definite assignment 快照

    fn snapshot_assignments(&self) -> Vec<HashMap<String, bool>> {
        self.scopes
            .iter()
            .map(|s| s.iter().map(|(k, v)| (k.clone(), v.assigned)).collect())
            .collect()
    }

    fn restore_assignments(&mut self, snap: &[HashMap<String, bool>]) {
        for (scope, snap_scope) in self.scopes.iter_mut().zip(snap.iter()) {
            for (name, info) in scope.iter_mut() {
                if let Some(a) = snap_scope.get(name) {
                    info.assigned = *a;
                }
            }
        }
    }

    fn is_type_var(&self, name: &str) -> bool {
        self.type_scopes
            .iter()
            .rev()
            .any(|s| s.iter().any(|p| p.name == name))
    }

    // ------------------------------------------------------------ 名称解析

    fn resolve_java_name(&self, raw: &str) -> String {
        if raw.contains('.') {
            if let Some((head, rest)) = raw.split_once('.') {
                if let Some(full) = self.imports.get(head) {
                    return format!("{full}.{rest}");
                }
            }
            return raw.to_string();
        }
        if let Some(full) = self.imports.get(raw) {
            return full.clone();
        }
        raw.to_string()
    }

    fn is_known_class(&mut self, name: &str) -> bool {
        if self.classes.contains_key(simple_name(name)) {
            return true;
        }
        let full = self.resolve_java_name(name);
        if java::is_class(self.env, &full) {
            return true;
        }
        // 通配导入：逐个尝试
        for w in &self.wildcards {
            let candidate = format!("{w}.{name}");
            if java::is_class(self.env, &candidate) {
                return true;
            }
        }
        false
    }

    fn java_type_params(&mut self, class: &str) -> Option<Vec<TypeParamDecl>> {
        if let Some(v) = self.java_cache.get(class) {
            return v.clone();
        }
        let exists = java::is_class(self.env, class);
        if !exists {
            self.java_cache.insert(class.to_string(), None);
            return None;
        }
        let raw = java::type_params(self.env, class);
        let params: Vec<TypeParamDecl> = raw
            .into_iter()
            .map(|(name, bounds)| TypeParamDecl {
                name,
                bounds: bounds.iter().filter_map(|b| parse_type_str(b)).collect(),
            })
            .collect();
        self.java_cache.insert(class.to_string(), Some(params.clone()));
        Some(params)
    }

    /// 顺带把通配导入展开成完整类名。
    fn expand_name(&mut self, raw: &str) -> String {
        let full = self.resolve_java_name(raw);
        if full.contains('.') || java::is_class(self.env, &full) {
            return full;
        }
        for w in &self.wildcards {
            let candidate = format!("{w}.{raw}");
            if java::is_class(self.env, &candidate) {
                return candidate;
            }
        }
        full
    }

    // ------------------------------------------------------------ 类型检查

    fn check_type_params(&mut self, params: &[TypeParamDecl]) -> Result<(), String> {
        let mut seen = HashSet::new();
        for p in params {
            if !seen.insert(p.name.clone()) {
                return Err(format!("duplicate type parameter {}", p.name));
            }
        }
        for p in params {
            for b in &p.bounds {
                if is_primitive(&b.raw) {
                    return Err(format!("bound of type parameter {} cannot be the primitive type {}", p.name, b.raw));
                }
                self.check_type_ref(b)?;
            }
        }
        Ok(())
    }

    fn check_type_ref(&mut self, t: &TypeRef) -> Result<(), String> {
        if self.is_type_var(&t.raw) {
            if !t.args.is_empty() {
                return Err(format!("type variable {} cannot have type arguments", t.raw));
            }
            return Ok(());
        }
        if !t.is_generic() {
            return Ok(());
        }
        // 先递归检查实参本身
        for a in &t.args {
            match a {
                TypeArg::Concrete(x) => self.check_type_ref(x)?,
                TypeArg::Wildcard { bound: Some(b), .. } => self.check_type_ref(b)?,
                _ => {}
            }
        }
        let expected = if let Some(def) = self.classes.get(simple_name(&t.raw)) {
            Some(def.type_params.clone())
        } else {
            let full = self.expand_name(&t.raw);
            self.java_type_params(&full)
        };
        let params = match expected {
            Some(p) => p,
            None => return Ok(()),
        };
        if params.len() != t.args.len() {
            return Err(format!(
                "type {} requires {} type arguments but {} were given",
                t.raw,
                params.len(),
                t.args.len()
            ));
        }
        self.check_type_args(&t.args, &params)
    }

    fn check_type_args(
        &mut self,
        args: &[TypeArg],
        params: &[TypeParamDecl],
    ) -> Result<(), String> {
        for (i, arg) in args.iter().enumerate() {
            let param = match params.get(i) {
                Some(p) => p,
                None => continue,
            };
            match arg {
                TypeArg::Concrete(a) => {
                    // 多重边界（`<T extends A & B>`）要求每个上界都满足。
                    for b in &param.bounds {
                        if let Some(false) = self.assig(a, b) {
                            return Err(format!(
                                "type argument {} does not satisfy the bound {} of {}",
                                a.display(),
                                param.name,
                                b.display()
                            ));
                        }
                    }
                }
                TypeArg::Wildcard {
                    bound: Some(b),
                    upper: true,
                } => {
                    for pb in &param.bounds {
                        if let Some(false) = self.assig(b, pb) {
                            return Err(format!(
                                "wildcard bound {} exceeds the bound {} of {}",
                                b.display(),
                                param.name,
                                pb.display()
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// 类型可赋值性；None 表示无法判断（动态放行）。
    fn assig(&mut self, from: &TypeRef, to: &TypeRef) -> Option<bool> {
        if self.is_type_var(&from.raw) || self.is_type_var(&to.raw) {
            return None;
        }
        if from.dims != to.dims {
            if from.dims > 0 && to.dims == 0 {
                return Some(is_object(&to.raw));
            }
            return Some(false);
        }
        if from.dims > 0 {
            let f = TypeRef {
                raw: from.raw.clone(),
                args: Vec::new(),
                dims: from.dims - 1,
            };
            let t = TypeRef {
                raw: to.raw.clone(),
                args: Vec::new(),
                dims: to.dims - 1,
            };
            return self.assig(&f, &t);
        }
        let fp = is_primitive(&from.raw);
        let tp = is_primitive(&to.raw);
        if fp && tp {
            return Some(from.raw == to.raw || numeric_widens(&from.raw, &to.raw));
        }
        if fp != tp {
            if fp {
                let boxed = boxed_name(&from.raw)?;
                let target = self.expand_name(&to.raw);
                if !java::is_class(self.env, &target) {
                    return None;
                }
                return java::is_assignable(self.env, boxed, &target);
            }
            // 引用 → 基本类型：只接受明确的包装类。
            let src = self.expand_name(&from.raw);
            let boxed = boxed_name(&to.raw)?;
            if !java::is_class(self.env, &src) {
                return None;
            }
            return java::is_assignable(self.env, &src, boxed);
        }
        if simple_name(&from.raw) == simple_name(&to.raw) {
            return Some(true);
        }
        // 脚本类：沿继承链查找
        if self.classes.contains_key(simple_name(&from.raw))
            || self.classes.contains_key(simple_name(&to.raw))
        {
            let froms = self.script_supertypes(&from.raw);
            if froms.iter().any(|n| same_raw(n, &to.raw)) {
                return Some(true);
            }
            // 继承链末端若是脚本类，可以确定地说“不相关”
            let all_script = froms.iter().all(|n| self.classes.contains_key(simple_name(n)));
            if all_script {
                return Some(false);
            }
            return None;
        }
        let f = self.expand_name(&from.raw);
        let t = self.expand_name(&to.raw);
        if !java::is_class(self.env, &f) || !java::is_class(self.env, &t) {
            return None;
        }
        java::is_assignable(self.env, &f, &t)
    }

    fn script_supertypes(&self, name: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![name.to_string()];
        let mut seen = HashSet::new();
        while let Some(c) = stack.pop() {
            if !seen.insert(c.clone()) {
                continue;
            }
            out.push(c.clone());
            if let Some(d) = self.classes.get(simple_name(&c)) {
                // 没有显式 extends 的脚本类/接口隐含继承 java.lang.Object，
                // 否则泛型上界 Object 会被误判为不满足。
                match &d.super_name {
                    Some(s) => stack.push(s.clone()),
                    None => stack.push("java.lang.Object".to_string()),
                }
                for i in &d.interfaces {
                    stack.push(i.clone());
                }
            }
        }
        out
    }

    fn find_script_method(
        &self,
        def: &ClassDef,
        name: &str,
        argc: usize,
        is_static: bool,
    ) -> Option<Rc<MethodDef>> {
        let mut cur = Some(def.name.clone());
        let mut seen = HashSet::new();
        while let Some(cname) = cur {
            if !seen.insert(cname.clone()) {
                break;
            }
            let d = match self.classes.get(simple_name(&cname)) {
                Some(d) => d,
                None => break,
            };
            for m in &d.methods {
                if m.name != name {
                    continue;
                }
                if is_static && !m.is_static {
                    continue;
                }
                let arity = if m.varargs {
                    argc + 1 >= m.params.len()
                } else {
                    argc == m.params.len()
                };
                if arity {
                    return Some(m.clone());
                }
            }
            cur = d.super_name.clone();
        }
        None
    }

    /// 求 src 作为 target 超类型时的实际泛型形态。
    fn supertype_view(&mut self, src: &TypeRef, target: &str) -> Option<TypeRef> {
        let mut seen = HashSet::new();
        self.find_view(src, target, &mut seen)
    }

    fn find_view(
        &mut self,
        t: &TypeRef,
        target: &str,
        seen: &mut HashSet<String>,
    ) -> Option<TypeRef> {
        if same_raw(&t.raw, target) {
            return Some(t.clone());
        }
        let def = match self.classes.get(simple_name(&t.raw)).cloned() {
            Some(d) => d,
            None => {
                let from = self.expand_name(&t.raw);
                let want = self.expand_name(target);
                let enc = java::supertype_of(self.env, &from, &want)?;
                let mut view = parse_type_str(&enc)?;
                // 反射只按原始类查找，超类型视图里残留的类型变量需用源实参具体化。
                if !t.args.is_empty() {
                    if let Some(params) = self.java_type_params(&from) {
                        if !params.is_empty() {
                            let m = java_arg_map(&params, &t.args);
                            view = subst_type(&view, &m);
                        }
                    }
                }
                return Some(view);
            }
        };
        if !seen.insert(def.name.clone()) {
            return None;
        }
        let map = class_arg_map(&def, &t.args);
        if let Some(s) = &def.super_type {
            let sub = subst_type(s, &map);
            if let Some(v) = self.find_view(&sub, target, seen) {
                return Some(v);
            }
        }
        for i in &def.interface_types {
            let sub = subst_type(i, &map);
            if let Some(v) = self.find_view(&sub, target, seen) {
                return Some(v);
            }
        }
        None
    }

    /// 宽松赋值检查：只检查带泛型实参的目标类型。
    fn check_assign(&mut self, src: &Ty, dst: &TypeRef, ctx: &str) -> Result<(), String> {
        // null 只能赋给引用类型（含数组）。
        if matches!(src, Ty::Null) {
            if is_primitive(&dst.raw) && dst.dims == 0 {
                return Err(format!("{}: incompatible types: null cannot be converted to the primitive type {}", ctx, dst.display()));
            }
            return Ok(());
        }
        if !dst.is_generic() || dst.dims > 0 {
            return Ok(());
        }
        let src_ref = match self.ty_ref(src) {
            Some(t) => t,
            None => return Ok(()),
        };
        if self.is_type_var(&src_ref.raw) || self.is_type_var(&dst.raw) {
            return Ok(());
        }
        if let Some(view) = self.supertype_view(&src_ref, &dst.raw) {
            if let Some(false) = self.args_compatible(&view.args, &dst.args) {
                return Err(format!(
                    "{}: generic type arguments of {} and {} are incompatible",
                    ctx,
                    src_ref.display(),
                    dst.display()
                ));
            }
            return Ok(());
        }
        if let Some(false) = self.assig(&strip_args(&src_ref), &strip_args(dst)) {
            return Err(format!(
                "{}: incompatible types: {} cannot be converted to {}",
                ctx,
                src_ref.display(),
                dst.display()
            ));
        }
        Ok(())
    }

    /// 严格赋值检查：用于已经被泛型签名具体化的方法形参。
    fn check_assign_strict(
        &mut self,
        src: &Ty,
        dst: &TypeRef,
        ctx: &str,
    ) -> Result<(), String> {
        if matches!(src, Ty::Null) {
            return self.check_assign(src, dst, ctx);
        }
        let src_ref = match self.ty_ref(src) {
            Some(t) => t,
            None => return Ok(()),
        };
        if self.is_type_var(&src_ref.raw) || self.is_type_var(&dst.raw) {
            return Ok(());
        }
        if let Some(false) = self.assig(&src_ref, dst) {
            return Err(format!(
                "{}: incompatible types: {} and {}",
                ctx,
                src_ref.display(),
                dst.display()
            ));
        }
        self.check_assign(src, dst, ctx)
    }

    fn args_compatible(&mut self, src: &[TypeArg], dst: &[TypeArg]) -> Option<bool> {
        if src.is_empty() || dst.is_empty() {
            return None;
        }
        if src.len() != dst.len() {
            return Some(false);
        }
        let mut unknown = false;
        for (s, d) in src.iter().zip(dst.iter()) {
            match self.arg_compatible(s, d) {
                Some(false) => return Some(false),
                None => unknown = true,
                Some(true) => {}
            }
        }
        if unknown {
            None
        } else {
            Some(true)
        }
    }

    fn arg_compatible(&mut self, src: &TypeArg, dst: &TypeArg) -> Option<bool> {
        match dst {
            TypeArg::Concrete(d) => match src {
                TypeArg::Concrete(s) => self.type_equivalent(s, d),
                // 通配符来源无法安全当作具体类型，放行
                _ => None,
            },
            TypeArg::Wildcard {
                bound: Some(d),
                upper,
            } => match src {
                TypeArg::Concrete(s) => {
                    if *upper {
                        self.assig(s, d)
                    } else {
                        self.assig(d, s)
                    }
                }
                TypeArg::Wildcard {
                    bound: Some(s),
                    upper: su,
                } => {
                    if *su && *upper {
                        self.assig(s, d)
                    } else {
                        None
                    }
                }
                _ => None,
            },
            TypeArg::Wildcard { bound: None, .. } => None,
        }
    }

    /// 泛型实参的等价性（Java 泛型不协变）。
    fn type_equivalent(&mut self, a: &TypeRef, b: &TypeRef) -> Option<bool> {
        if a.dims != b.dims {
            return Some(false);
        }
        if same_raw(&a.raw, &b.raw) {
            if a.args.is_empty() || b.args.is_empty() {
                return None;
            }
            return self.args_compatible(&a.args, &b.args);
        }
        if self.is_known_class(&a.raw) && self.is_known_class(&b.raw) {
            Some(false)
        } else {
            None
        }
    }

    fn ty_ref(&self, t: &Ty) -> Option<TypeRef> {
        match t {
            Ty::Ref(r) => Some(r.clone()),
            Ty::Prim(p) => Some(TypeRef::new(p.clone())),
            _ => None,
        }
    }

    fn raw_of_ty(&self, t: &Ty) -> Option<String> {
        match t {
            Ty::Ref(r) => Some(encoded_raw(r)),
            Ty::Prim(p) => Some(p.clone()),
            _ => None,
        }
    }

    /// 条件表达式的合并类型（最小推断）：null 取另一侧，数值取较宽者，
    /// 引用类型取可赋值方向的较宽者，其余仍保持未知。
    fn common_ty(&mut self, a: Ty, b: Ty) -> Ty {
        if let (Ty::Prim(_), Ty::Prim(_)) = (&a, &b) {
            return numeric_result(&a, &b);
        }
        if let (Some(x), Some(y)) = (self.ty_ref(&a), self.ty_ref(&b)) {
            if x == y {
                return Ty::Ref(x);
            }
            if let Some(true) = self.assig(&x, &y) {
                return Ty::Ref(y);
            }
            if let Some(true) = self.assig(&y, &x) {
                return Ty::Ref(x);
            }
            // 同一原始类型但实参不同：退化为原始类型。
            if same_raw(&x.raw, &y.raw) && x.dims == y.dims {
                return Ty::Ref(strip_args(&x));
            }
            return Ty::Unknown;
        }
        match (&a, &b) {
            (Ty::Null, _) => b,
            (_, Ty::Null) => a,
            _ => Ty::Unknown,
        }
    }

    // ------------------------------------------------------------ 声明

    fn check_class(&mut self, def: &ClassDef) -> Result<(), String> {
        self.type_scopes.push(def.type_params.clone());
        self.check_type_params(&def.type_params)?;
        if let Some(s) = &def.super_type {
            self.check_type_ref(s)?;
        }
        for i in &def.interface_types {
            self.check_type_ref(i)?;
        }
        for f in &def.fields {
            self.check_type_ref(&f.ty)?;
            if let Some(init) = &f.init {
                let t = self.infer(init)?;
                self.check_assign(&t, &f.ty, &format!("field {}", f.name))?;
            }
        }
        for t in &def.component_types {
            self.check_type_ref(t)?;
        }
        for m in &def.methods {
            self.check_method(def, m, false)?;
        }
        for c in &def.ctors {
            self.check_method(def, c, true)?;
        }
        self.type_scopes.pop();
        for n in &def.nested {
            self.check_class(n)?;
        }
        Ok(())
    }

    fn check_method(
        &mut self,
        def: &ClassDef,
        m: &MethodDef,
        is_ctor: bool,
    ) -> Result<(), String> {
        self.type_scopes.push(m.type_params.clone());
        self.check_type_params(&m.type_params)?;
        let this_ty = class_self_type(def);
        self.this_stack.push(this_ty.clone());
        self.scopes.push(HashMap::new());
        for p in &m.params {
            self.check_type_ref(&p.ty)?;
            self.declare_var(&p.name, p.ty.clone());
        }
        let ret = if is_ctor { Some(this_ty) } else { m.ret.clone() };
        if let Some(r) = &ret {
            self.check_type_ref(r)?;
        }
        self.ret_stack.push(ret);
        let result = self.check_block(&m.body);
        self.ret_stack.pop();
        self.scopes.pop();
        self.this_stack.pop();
        self.type_scopes.pop();
        result
    }

    fn check_func(&mut self, f: &FuncDef) -> Result<(), String> {
        self.type_scopes.push(f.type_params.clone());
        self.check_type_params(&f.type_params)?;
        self.scopes.push(HashMap::new());
        for p in &f.params {
            self.check_type_ref(&p.ty)?;
            self.declare_var(&p.name, p.ty.clone());
        }
        if let Some(r) = &f.ret {
            self.check_type_ref(r)?;
        }
        self.ret_stack.push(f.ret.clone());
        let result = self.check_block(&f.body);
        self.ret_stack.pop();
        self.scopes.pop();
        self.type_scopes.pop();
        result
    }

    // ------------------------------------------------------------ 语句

    fn check_block(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        self.scopes.push(HashMap::new());
        let mut result = Ok(());
        for s in stmts {
            if let Err(e) = self.check_stmt(s) {
                result = Err(e);
                break;
            }
        }
        self.scopes.pop();
        result
    }

    fn check_stmt(&mut self, stmt: &Stmt) -> Result<(), String> {
        match stmt {
            Stmt::Expr(e) => {
                self.infer(e)?;
                Ok(())
            }
            Stmt::Decl(items) => {
                let var_count = items.iter().filter(|i| i.ty.raw == "var").count();
                for item in items {
                    if item.ty.raw == "var" {
                        // Java 10 的 var：由初始化表达式推断类型。
                        if !item.ty.args.is_empty() || item.ty.dims > 0 {
                            return Err(format!("var cannot declare type parameters or array dimensions: {}", item.name));
                        }
                        if var_count > 1 {
                            return Err("var cannot be used in a multi-variable declaration".to_string());
                        }
                        let Some(init) = &item.init else {
                            return Err(format!("var {} must be initialized", item.name));
                        };
                        let t = self.infer(init)?;
                        let ty = match &t {
                            Ty::Null => {
                                return Err(format!("var {} cannot be initialized with null", item.name))
                            }
                            Ty::Lambda => {
                                return Err(format!(
                                    "cannot infer the type of var {} (a target type is required)",
                                    item.name
                                ))
                            }
                            // 无法确定时保持动态语义。
                            _ => self.ty_ref(&t).unwrap_or_else(|| TypeRef::new("var")),
                        };
                        self.declare_var(&item.name, ty);
                        continue;
                    }
                    self.check_type_ref(&item.ty)?;
                    if let Some(init) = &item.init {
                        let t = self.infer(init)?;
                        self.check_assign(&t, &item.ty, &format!("variable {}", item.name))?;
                    }
                    self.declare_var_with(
                        &item.name,
                        item.ty.clone(),
                        item.init.is_some(),
                    );
                }
                Ok(())
            }
            Stmt::Block(b) => self.check_block(b),
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                // 条件中 instanceof 的流类型只在 then 分支内可见。
                let snap = self.snapshot_assignments();
                self.scopes.push(HashMap::new());
                let mut result = self.infer(cond).map(|_| ());
                if result.is_ok() {
                    result = self.check_stmt(then_branch);
                }
                self.scopes.pop();
                result?;
                let then_state = self.snapshot_assignments();
                self.restore_assignments(&snap);
                let else_state = if let Some(e) = else_branch {
                    self.check_stmt(e)?;
                    self.snapshot_assignments()
                } else {
                    snap.clone()
                };
                let merged = intersect_snapshots(&then_state, &else_state);
                self.restore_assignments(&merged);
                Ok(())
            }
            Stmt::While { cond, body } => {
                let snap = self.snapshot_assignments();
                self.scopes.push(HashMap::new());
                let mut result = self.infer(cond).map(|_| ());
                if result.is_ok() {
                    result = self.check_stmt(body);
                }
                self.scopes.pop();
                result?;
                // 循环体可能一次都不执行。
                self.restore_assignments(&snap);
                Ok(())
            }
            Stmt::DoWhile { body, cond } => {
                self.scopes.push(HashMap::new());
                let mut result = self.check_stmt(body);
                if result.is_ok() {
                    result = self.infer(cond).map(|_| ());
                }
                self.scopes.pop();
                result
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                self.scopes.push(HashMap::new());
                if let Some(i) = init {
                    self.check_stmt(i)?;
                }
                // init 一定会执行，之后的状态作为循环后的状态。
                let after_init = self.snapshot_assignments();
                if let Some(c) = cond {
                    self.infer(c)?;
                }
                if let Some(u) = update {
                    self.infer(u)?;
                }
                let r = self.check_stmt(body);
                self.scopes.pop();
                r?;
                self.restore_assignments(&after_init);
                Ok(())
            }
            Stmt::ForEach {
                ty,
                name,
                iter,
                body,
            } => {
                let snap = self.snapshot_assignments();
                let iter_ty = self.infer(iter)?;
                let elem = self.element_type(&iter_ty);
                self.scopes.push(HashMap::new());
                let var_ty = match ty {
                    Some(t) if t.raw == "var" => {
                        if !t.args.is_empty() || t.dims > 0 {
                            return Err(format!("var cannot declare type parameters or array dimensions: {name}"));
                        }
                        match &elem {
                            Some(Ty::Ref(r)) => r.clone(),
                            Some(Ty::Prim(p)) => TypeRef::new(p.clone()),
                            _ => TypeRef::new("Object"),
                        }
                    }
                    Some(t) => {
                        self.check_type_ref(t)?;
                        if let Some(e) = &elem {
                            self.check_assign(e, t, &format!("for-each variable {}", name))?;
                        }
                        t.clone()
                    }
                    None => match &elem {
                        Some(Ty::Ref(t)) => t.clone(),
                        _ => TypeRef::new("Object"),
                    },
                };
                self.declare_var(name, var_ty);
                let r = self.check_stmt(body);
                self.scopes.pop();
                r?;
                // for-each 可能一次都不执行。
                self.restore_assignments(&snap);
                Ok(())
            }
            Stmt::Return(e) => {
                if let Some(expr) = e {
                    let t = self.infer(expr)?;
                    let expected = self.ret_stack.last().cloned().flatten();
                    if let Some(r) = expected {
                        self.check_assign(&t, &r, "return")?;
                    }
                }
                Ok(())
            }
            Stmt::Throw(e) => {
                self.infer(e)?;
                Ok(())
            }
            Stmt::Assert { cond, message } => {
                self.infer(cond)?;
                if let Some(m) = message {
                    self.infer(m)?;
                }
                Ok(())
            }
            Stmt::Yield(e) => {
                if let Some(expr) = e {
                    self.infer(expr)?;
                }
                Ok(())
            }
            Stmt::Try {
                resources,
                body,
                catches,
                finally,
            } => {
                let snap = self.snapshot_assignments();
                for r in resources {
                    self.infer(&r.init)?;
                }
                self.check_stmt(body)?;
                // try 正常结束后，任一 catch 也可能结束，取交集。
                let mut state = self.snapshot_assignments();
                for c in catches {
                    self.restore_assignments(&snap);
                    self.scopes.push(HashMap::new());
                    let ty = c
                        .types
                        .first()
                        .map(|t| TypeRef::new(t.clone()))
                        .unwrap_or_else(|| TypeRef::new("Object"));
                    self.declare_var(&c.var, ty);
                    let r = self.check_block(&c.body);
                    self.scopes.pop();
                    r?;
                    state = intersect_snapshots(&state, &self.snapshot_assignments());
                }
                self.restore_assignments(&state);
                if let Some(f) = finally {
                    self.check_stmt(f)?;
                }
                Ok(())
            }
            Stmt::Switch { subject, sections } => {
                self.infer(subject)?;
                let snap = self.snapshot_assignments();
                let mut has_default = false;
                let mut merged: Option<Vec<HashMap<String, bool>>> = None;
                for section in sections {
                    self.restore_assignments(&snap);
                    self.scopes.push(HashMap::new());
                    match section {
                        SwitchSection::Case {
                            labels,
                            guard,
                            body,
                            ..
                        } => {
                            for l in labels {
                                if let SwitchLabel::Pattern(p) = l {
                                    self.bind_pattern(p);
                                }
                            }
                            if let Some(g) = guard {
                                self.infer(g)?;
                            }
                            for s in body {
                                self.check_stmt(s)?;
                            }
                        }
                        SwitchSection::Default { body, .. } => {
                            has_default = true;
                            for s in body {
                                self.check_stmt(s)?;
                            }
                        }
                    }
                    self.scopes.pop();
                    let s = self.snapshot_assignments();
                    merged = Some(match merged {
                        Some(m) => intersect_snapshots(&m, &s),
                        None => s,
                    });
                }
                if sections.iter().any(|s| {
                    matches!(
                        s,
                        SwitchSection::Case { labels, .. }
                            if labels.iter().any(|l| matches!(l, SwitchLabel::NullDefault))
                    )
                }) {
                    has_default = true;
                }
                // 没有 default 时 switch 可能不执行任何分支。
                match merged {
                    Some(m) if has_default => self.restore_assignments(&m),
                    _ => self.restore_assignments(&snap),
                }
                Ok(())
            }
            Stmt::Func(f) => self.check_func(f),
            Stmt::Class(d) => self.check_class(d),
            Stmt::Labeled { body, .. } => self.check_stmt(body),
            Stmt::Break(_) | Stmt::Continue(_) | Stmt::Import { .. } => Ok(()),
        }
    }

    fn bind_pattern(&mut self, p: &Pattern) {
        match p {
            Pattern::Type {
                type_name,
                binding: Some(name),
            } => self.declare_var(name, TypeRef::new(type_name.clone())),
            Pattern::Type { .. } => {}
            Pattern::Record {
                type_name,
                components,
            } => {
                let types = self
                    .classes
                    .get(simple_name(type_name))
                    .map(|d| d.component_types.clone())
                    .unwrap_or_default();
                for (i, c) in components.iter().enumerate() {
                    if let Pattern::Type {
                        binding: Some(name),
                        ..
                    } = c
                    {
                        let ty = types
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| TypeRef::new("Object"));
                        self.declare_var(name, ty);
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ 表达式推断

    fn infer(&mut self, e: &Expr) -> Result<Ty, String> {
        match e {
            Expr::Int(_) => Ok(Ty::Prim("int".to_string())),
            Expr::Long(_) => Ok(Ty::Prim("long".to_string())),
            Expr::Float(_) => Ok(Ty::Prim("double".to_string())),
            Expr::Float32(_) => Ok(Ty::Prim("float".to_string())),
            Expr::Str(_) => Ok(Ty::Ref(TypeRef::new("java.lang.String"))),
            Expr::Char(_) => Ok(Ty::Prim("char".to_string())),
            Expr::Bool(_) => Ok(Ty::Prim("boolean".to_string())),
            Expr::Null => Ok(Ty::Null),
            Expr::Var(name) => {
                if let Some(info) = self.lookup_var_info(name) {
                    if !info.assigned {
                        return Err(format!("variable {name} might not have been initialized"));
                    }
                    return Ok(Ty::Ref(info.ty.clone()));
                }
                if self.is_type_var(name) {
                    return Ok(Ty::Ref(TypeRef::new(name.clone())));
                }
                Ok(Ty::Unknown)
            }
            Expr::This => match self.this_stack.last() {
                Some(t) => Ok(Ty::Ref(t.clone())),
                None => Ok(Ty::Unknown),
            },
            Expr::Super => Ok(Ty::Unknown),
            Expr::ArrayLit(items) => {
                let mut elem: Option<TypeRef> = None;
                for it in items {
                    let t = self.infer(it)?;
                    if let Some(r) = self.ty_ref(&t) {
                        if elem.is_none() {
                            elem = Some(r);
                        }
                    }
                }
                let mut t = elem.unwrap_or_else(|| TypeRef::new("Object"));
                t.dims += 1;
                Ok(Ty::Ref(t))
            }
            Expr::Assign(lhs, rhs) => {
                let rt = self.infer(rhs)?;
                // 左值不参与“读取未赋值变量”的检查。
                let lt = match &**lhs {
                    Expr::Var(name) => match self.lookup_var(name) {
                        Some(t) => Ty::Ref(t),
                        None => Ty::Unknown,
                    },
                    _ => self.infer(lhs)?,
                };
                if let Some(dst) = self.ty_ref(&lt) {
                    self.check_assign(&rt, &dst, "assignment")?;
                }
                if let Expr::Var(name) = &**lhs {
                    self.mark_assigned(name);
                }
                Ok(lt)
            }
            Expr::OpAssign(_, lhs, rhs) => {
                self.infer(rhs)?;
                let lt = self.infer(lhs)?;
                if let Expr::Var(name) = &**lhs {
                    self.mark_assigned(name);
                }
                Ok(lt)
            }
            Expr::Binary(op, a, b) => {
                let ta = self.infer(a)?;
                let tb = self.infer(b)?;
                Ok(match op {
                    BinOp::Eq
                    | BinOp::Ne
                    | BinOp::Lt
                    | BinOp::Gt
                    | BinOp::Le
                    | BinOp::Ge
                    | BinOp::And
                    | BinOp::Or => Ty::Prim("boolean".to_string()),
                    BinOp::Add => {
                        if is_string_ty(&ta) || is_string_ty(&tb) {
                            Ty::Ref(TypeRef::new("java.lang.String"))
                        } else {
                            numeric_result(&ta, &tb)
                        }
                    }
                    _ => numeric_result(&ta, &tb),
                })
            }
            Expr::Unary(_, a) => self.infer(a),
            Expr::Ternary(c, a, b) => {
                self.infer(c)?;
                let ta = self.infer(a)?;
                let tb = self.infer(b)?;
                Ok(self.common_ty(ta, tb))
            }
            Expr::Call(callee, args) => self.infer_call(callee, args),
            Expr::TypedCall {
                callee,
                type_args,
                args,
            } => self.infer_call_ex(callee, args, Some(type_args)),
            Expr::New(t, args) => self.infer_new(t, args),
            Expr::NewAnon { base, args, def } => {
                let ty = self.infer_new(base, args)?;
                self.check_class(def)?;
                Ok(ty)
            }
            Expr::NewInner { outer, name: _, args } => {
                self.infer(outer)?;
                for a in args {
                    self.infer(a)?;
                }
                Ok(Ty::Unknown)
            }
            Expr::NewArray {
                elem_type,
                dims,
                init,
            } => {
                // Java 不允许创建泛型数组，`new List<?>[3]` 例外。
                if has_bounded_arg(elem_type) {
                    return Err(format!("cannot create a generic array {}[]", elem_type.display()));
                }
                self.check_type_ref(elem_type)?;
                for d in dims.iter().flatten() {
                    self.infer(d)?;
                }
                if let Some(i) = init {
                    self.infer(i)?;
                }
                let mut t = elem_type.clone();
                t.dims += 1;
                Ok(Ty::Ref(t))
            }
            Expr::Member(obj, name) => self.infer_member(obj, name),
            Expr::Index(obj, idx) => {
                let t = self.infer(obj)?;
                self.infer(idx)?;
                match self.element_type(&t) {
                    Some(x) => Ok(x),
                    None => Ok(Ty::Unknown),
                }
            }
            Expr::Cast(t, inner) => {
                self.check_type_ref(t)?;
                let src = self.infer(inner)?;
                self.check_cast(&src, t)?;
                Ok(Ty::Ref(t.clone()))
            }
            Expr::InstanceOf(inner, ty, binding) => {
                self.infer(inner)?;
                if let Some(name) = binding {
                    self.declare_var(name, TypeRef::new(ty.clone()));
                }
                Ok(Ty::Prim("boolean".to_string()))
            }
            Expr::InstanceOfPattern(inner, pattern) => {
                self.infer(inner)?;
                self.bind_pattern(pattern);
                Ok(Ty::Prim("boolean".to_string()))
            }
            Expr::ClassLit(_) => Ok(Ty::Ref(TypeRef::new("java.lang.Class"))),
            Expr::Switch { subject, sections } => {
                let subj_ty = self.infer(subject)?;
                let mut result: Option<TypeRef> = None;
                for section in sections {
                    self.scopes.push(HashMap::new());
                    match section {
                        SwitchSection::Case {
                            labels,
                            guard,
                            body,
                            arrow,
                        } => {
                            for l in labels {
                                if let SwitchLabel::Pattern(p) = l {
                                    self.bind_pattern(p);
                                }
                            }
                            if let Some(g) = guard {
                                self.infer(g)?;
                            }
                            if let Some(t) = self.section_type(body, *arrow)? {
                                if result.is_none() {
                                    result = Some(t);
                                }
                            }
                        }
                        SwitchSection::Default { body, arrow } => {
                            if let Some(t) = self.section_type(body, *arrow)? {
                                if result.is_none() {
                                    result = Some(t);
                                }
                            }
                        }
                    }
                    self.scopes.pop();
                }
                if let Some(msg) = self.switch_exhaustive_check(&subj_ty, sections) {
                    return Err(msg);
                }
                Ok(result.map(Ty::Ref).unwrap_or(Ty::Unknown))
            }
            Expr::IncDec { target, .. } => self.infer(target),
            Expr::Lambda { .. } => Ok(Ty::Lambda),
            Expr::MethodRef(_, _) => Ok(Ty::Unknown),
        }
    }

    /// switch 表达式必须穷尽：有 default / 模式标签时交给运行期判断。
    fn switch_exhaustive_check(&self, subject: &Ty, sections: &[SwitchSection]) -> Option<String> {
        let mut covered: Vec<String> = Vec::new();
        for s in sections {
            match s {
                SwitchSection::Default { .. } => return None,
                SwitchSection::Case { labels, .. } => {
                    for l in labels {
                        match l {
                            // `case null, default` 已提供兜底
                            SwitchLabel::NullDefault => return None,
                            SwitchLabel::Pattern(_) => return None,
                            SwitchLabel::Null => covered.push("null".to_string()),
                            SwitchLabel::Expr(e) => match const_label_name(e) {
                                Some(n) => covered.push(n),
                                // 非常量标签无法静态判断
                                None => return None,
                            },
                        }
                    }
                }
            }
        }
        match subject {
            Ty::Prim(p) if p == "boolean" => {
                if covered.iter().any(|c| c == "true") && covered.iter().any(|c| c == "false") {
                    None
                } else {
                    Some("the switch expression must cover both true and false".to_string())
                }
            }
            // 数值、char 等基本类型必须提供 default
            Ty::Prim(_) => Some("the switch expression is not exhaustive (missing default)".to_string()),
            Ty::Ref(r) => {
                if self.is_type_var(&r.raw) {
                    return None;
                }
                if let Some(def) = self.classes.get(simple_name(&r.raw)) {
                    if def.kind == ClassKind::Enum {
                        let missing = def
                            .enum_consts
                            .iter()
                            .any(|c| !covered.iter().any(|x| *x == c.name));
                        return if missing {
                            Some(format!("the switch expression must cover all constants of {}", def.name))
                        } else {
                            None
                        };
                    }
                    return Some("the switch expression is not exhaustive (missing default)".to_string());
                }
                // String / 包装类等已知必须提供 default；其余 Java 枚举类型无法静态确认。
                if matches!(
                    simple_name(&r.raw),
                    "String" | "Integer" | "Character" | "Byte" | "Short" | "Boolean"
                ) {
                    return Some("the switch expression is not exhaustive (missing default)".to_string());
                }
                None
            }
            _ => None,
        }
    }

    fn section_type(&mut self, body: &[Stmt], arrow: bool) -> Result<Option<TypeRef>, String> {
        let mut result: Option<TypeRef> = None;
        for s in body {
            if arrow {
                if let Stmt::Expr(e) = s {
                    let t = self.infer(e)?;
                    result = self.ty_ref(&t);
                    continue;
                }
            }
            if let Stmt::Yield(Some(e)) = s {
                let t = self.infer(e)?;
                result = self.ty_ref(&t);
                continue;
            }
            self.check_stmt(s)?;
        }
        Ok(result)
    }

    fn check_cast(&mut self, src: &Ty, dst: &TypeRef) -> Result<(), String> {
        let src_ref = match self.ty_ref(src) {
            Some(t) => t,
            None => return Ok(()),
        };
        if self.is_type_var(&src_ref.raw) || self.is_type_var(&dst.raw) {
            return Ok(());
        }
        // 基本类型之间允许任意强转（窄化也是合法的）
        if is_primitive(&src_ref.raw) && is_primitive(&dst.raw) {
            return Ok(());
        }
        if same_raw(&src_ref.raw, &dst.raw) && !src_ref.args.is_empty() {
            if let Some(false) = self.args_compatible(&src_ref.args, &dst.args) {
                return Err(format!(
                    "inconvertible types: cannot cast {} to {}",
                    src_ref.display(),
                    dst.display()
                ));
            }
            return Ok(());
        }
        // 完全无关的引用类型无法互转
        if let (Some(false), Some(false)) = (self.assig(&src_ref, dst), self.assig(dst, &src_ref))
        {
            return Err(format!(
                "inconvertible types: cannot cast {} to {}",
                src_ref.display(),
                dst.display()
            ));
        }
        Ok(())
    }

    fn element_type(&mut self, t: &Ty) -> Option<Ty> {
        let r = match t {
            Ty::Ref(r) => r,
            _ => return None,
        };
        if r.dims > 0 {
            let mut e = r.clone();
            e.dims -= 1;
            return Some(Ty::Ref(e));
        }
        let target = "java.lang.Iterable";
        if simple_name(&r.raw) == "Iterable" {
            if let Some(TypeArg::Concrete(a)) = r.args.first() {
                return Some(Ty::Ref(a.clone()));
            }
            return Some(Ty::Unknown);
        }
        if let Some(view) = self.supertype_view(r, target) {
            if let Some(TypeArg::Concrete(a)) = view.args.first() {
                return Some(Ty::Ref(a.clone()));
            }
        }
        None
    }

    fn infer_new(&mut self, t: &TypeRef, args: &[Expr]) -> Result<Ty, String> {
        self.check_type_ref(t)?;
        let mut arg_tys = Vec::with_capacity(args.len());
        for a in args {
            arg_tys.push(self.infer(a)?);
        }
        if let Some(def) = self.classes.get(simple_name(&t.raw)).cloned() {
            let class_map = class_arg_map(&def, &t.args);
            if let Some(ctor) = find_script_ctor(&def, arg_tys.len()) {
                for (i, p) in ctor.params.iter().enumerate() {
                    if let Some(a) = arg_tys.get(i) {
                        let pt = subst_type(&p.ty, &class_map);
                        let force = references_any(&p.ty, &class_map) || pt.is_generic();
                        let ctx = format!("{}: constructor argument {}", def.name, i + 1);
                        if force {
                            self.check_assign_strict(a, &pt, &ctx)?;
                        } else {
                            self.check_assign(a, &pt, &ctx)?;
                        }
                    }
                }
            }
            return Ok(Ty::Ref(t.clone()));
        }
        let owner = self.expand_name(&t.raw);
        let arg_names: Vec<Option<String>> = arg_tys.iter().map(|a| self.raw_of_ty(a)).collect();
        if let Some(sig) = java::generic_ctor(self.env, &owner, &arg_names) {
            let class_params = self.java_type_params(&owner).unwrap_or_default();
            let class_map = java_arg_map(&class_params, &t.args);
            let tparams = java_tparams(&sig.type_params);
            let params: Vec<TypeRef> = sig
                .params
                .iter()
                .filter_map(|s| parse_type_str(s))
                .collect();
            let tmap = self.infer_method_tvars(&tparams, &params, &arg_tys);
            self.check_type_params_bounds(&tparams, &tmap)?;
            for (i, p) in params.iter().enumerate() {
                if let Some(a) = arg_tys.get(i) {
                    let substituted = subst_type(p, &class_map);
                    let force = references_any(p, &class_map) || substituted.is_generic();
                    let pt = subst_type(&substituted, &tmap);
                    let ctx = format!("{}: constructor argument {}", t.raw, i + 1);
                    if force {
                        self.check_assign_strict(a, &pt, &ctx)?;
                    } else {
                        self.check_assign(a, &pt, &ctx)?;
                    }
                }
            }
        }
        Ok(Ty::Ref(t.clone()))
    }

    fn infer_call(&mut self, callee: &Expr, args: &[Expr]) -> Result<Ty, String> {
        self.infer_call_ex(callee, args, None)
    }

    /// explicit 对应 `.<T>foo(...)` 里的显式类型实参。
    fn infer_call_ex(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        explicit: Option<&[TypeRef]>,
    ) -> Result<Ty, String> {
        let mut arg_tys = Vec::with_capacity(args.len());
        for a in args {
            arg_tys.push(self.infer(a)?);
        }
        match callee {
            Expr::Member(recv, name) => self.infer_method_call(recv, name, &arg_tys, explicit),
            Expr::Var(name) => {
                if let Some(list) = self.funcs.get(name).cloned() {
                    if list.len() == 1 {
                        return self.check_func_call(&list[0], &arg_tys, explicit);
                    }
                    let cands: Vec<FuncDef> = list
                        .into_iter()
                        .filter(|f| {
                            if f.varargs {
                                arg_tys.len() + 1 >= f.params.len()
                            } else {
                                arg_tys.len() == f.params.len()
                            }
                        })
                        .collect();
                    match cands.len() {
                        1 => return self.check_func_call(&cands[0], &arg_tys, explicit),
                        // 多个候选：只按第一个返回声明类型，跳过实参检查，避免误报阻断整脚本。
                        n if n > 1 => {
                            return Ok(cands[0]
                                .ret
                                .as_ref()
                                .map(|r| Ty::Ref(r.clone()))
                                .unwrap_or(Ty::Unknown))
                        }
                        _ => return Ok(Ty::Unknown),
                    }
                }
                Ok(Ty::Unknown)
            }
            _ => {
                self.infer(callee)?;
                Ok(Ty::Unknown)
            }
        }
    }

    /// 方法类型变量的替换表：优先使用显式类型实参，否则从实参推断。
    fn method_tmap(
        &mut self,
        tparams: &[TypeParamDecl],
        params: &[TypeRef],
        args: &[Ty],
        explicit: Option<&[TypeRef]>,
        name: &str,
    ) -> Result<HashMap<String, TypeArg>, String> {
        let map = match explicit {
            Some(list) => {
                if list.len() != tparams.len() {
                    return Err(format!(
                        "method {} requires {} type arguments but {} were given",
                        name,
                        tparams.len(),
                        list.len()
                    ));
                }
                let mut m = HashMap::new();
                for (p, t) in tparams.iter().zip(list.iter()) {
                    self.check_type_ref(t)?;
                    m.insert(p.name.clone(), TypeArg::Concrete(t.clone()));
                }
                m
            }
            None => self.infer_method_tvars(tparams, params, args),
        };
        self.check_type_params_bounds(tparams, &map)?;
        Ok(map)
    }

    /// 通配符捕获的实参检查：`? super X` 只接受可赋给 X 的实参，
    /// `? extends X` 只接受 null。返回 true 表示已处理（调用方跳过后续检查）。
    fn check_capture_arg(
        &mut self,
        param: &TypeRef,
        map: &HashMap<String, TypeArg>,
        src: &Ty,
        ctx: &str,
    ) -> Result<bool, String> {
        if !param.args.is_empty() {
            return Ok(false);
        }
        let (upper, bound) = match map.get(&param.raw) {
            Some(TypeArg::Wildcard {
                bound: Some(b),
                upper,
            }) => (*upper, b),
            _ => return Ok(false),
        };
        let src_ref = match self.ty_ref(src) {
            Some(t) => t,
            None => return Ok(true),
        };
        if upper {
            return Err(format!(
                "{}: cannot pass a non-null argument to ? extends {}",
                ctx,
                bound.display()
            ));
        }
        if let Some(false) = self.assig(&src_ref, bound) {
            return Err(format!(
                "{}: {} cannot be converted to the lower bound of ? super {}",
                ctx,
                src_ref.display(),
                bound.display()
            ));
        }
        Ok(true)
    }

    fn check_func_call(
        &mut self,
        f: &FuncDef,
        arg_tys: &[Ty],
        explicit: Option<&[TypeRef]>,
    ) -> Result<Ty, String> {
        let params: Vec<TypeRef> = f.params.iter().map(|p| p.ty.clone()).collect();
        let tmap = self.method_tmap(&f.type_params, &params, arg_tys, explicit, &f.name)?;
        for (i, p) in params.iter().enumerate() {
            if let Some(a) = arg_tys.get(i) {
                let pt = subst_type(p, &tmap);
                let force = references_any(p, &tmap) || pt.is_generic();
                let ctx = format!("{}: argument {}", f.name, i + 1);
                if force {
                    self.check_assign_strict(a, &pt, &ctx)?;
                } else {
                    self.check_assign(a, &pt, &ctx)?;
                }
            }
        }
        Ok(f.ret
            .as_ref()
            .map(|r| Ty::Ref(subst_type(r, &tmap)))
            .unwrap_or(Ty::Unknown))
    }

    fn infer_method_call(
        &mut self,
        recv: &Expr,
        name: &str,
        arg_tys: &[Ty],
        explicit: Option<&[TypeRef]>,
    ) -> Result<Ty, String> {
        let mut static_owner: Option<String> = None;
        if let Expr::Var(n) = recv {
            if self.lookup_var(n).is_none() && self.is_known_class(n) {
                static_owner = Some(n.clone());
            }
        }
        let (owner, recv_args, is_static) = match static_owner {
            Some(n) => (self.expand_name(&n), Vec::new(), true),
            None => {
                let rt = self.infer(recv)?;
                match rt {
                    Ty::Ref(t) => {
                        let name = if t.dims > 0 {
                            "java.lang.Object".to_string()
                        } else {
                            self.expand_name(&t.raw)
                        };
                        (name, t.args.clone(), false)
                    }
                    _ => return Ok(Ty::Unknown),
                }
            }
        };

        // 脚本类方法
        if let Some(def) = self.classes.get(simple_name(&owner)).cloned() {
            if let Some(m) = self.find_script_method(&def, name, arg_tys.len(), is_static) {
                let class_map = class_arg_map(&def, &recv_args);
                let params: Vec<TypeRef> = m
                    .params
                    .iter()
                    .map(|p| subst_type(&p.ty, &class_map))
                    .collect();
                let tmap = self.method_tmap(&m.type_params, &params, arg_tys, explicit, name)?;
                for (i, p) in params.iter().enumerate() {
                    if let (Some(a), Some(orig)) = (arg_tys.get(i), m.params.get(i)) {
                        let ctx = format!("{}.{}: argument {}", def.name, name, i + 1);
                        if self.check_capture_arg(&orig.ty, &class_map, a, &ctx)? {
                            continue;
                        }
                        let pt = subst_type(p, &tmap);
                        let force = references_any(&orig.ty, &class_map)
                            || pt.is_generic()
                            || references_any(p, &tmap);
                        if force {
                            self.check_assign_strict(a, &pt, &ctx)?;
                        } else {
                            self.check_assign(a, &pt, &ctx)?;
                        }
                    }
                }
                let ret = m
                    .ret
                    .as_ref()
                    .map(|r| Ty::Ref(subst_type(&subst_type(r, &class_map), &tmap)))
                    .unwrap_or(Ty::Unknown);
                return Ok(ret);
            }
            // 脚本类没有匹配方法时，继续尝试 Java（可能继承自 Java 类）
        }

        let arg_names: Vec<Option<String>> = arg_tys.iter().map(|a| self.raw_of_ty(a)).collect();
        if let Some(sig) = java::generic_method(self.env, &owner, name, &arg_names) {
            let class_params = self.java_type_params(&owner).unwrap_or_default();
            let class_map = java_arg_map(&class_params, &recv_args);
            let params: Vec<TypeRef> = sig
                .params
                .iter()
                .filter_map(|s| parse_type_str(s))
                .collect();
            let tparams = java_tparams(&sig.type_params);
            let tmap = self.method_tmap(&tparams, &params, arg_tys, explicit, name)?;
            // 末位数组形参可能是可变参数：实参未按数组传入时逐个按元素类型检查。
            let vararg_elem: Option<TypeRef> = match params.last() {
                Some(p) if p.dims > 0 && arg_tys.len() >= params.len() => match arg_tys.get(params.len() - 1) {
                    Some(Ty::Ref(t)) if t.dims >= p.dims => None,
                    Some(_) => {
                        let mut e = p.clone();
                        e.dims -= 1;
                        Some(e)
                    }
                    None => None,
                },
                _ => None,
            };
            for (i, p) in params.iter().enumerate() {
                if let Some(a) = arg_tys.get(i) {
                    let ctx = format!("{}.{}: argument {}", name_short(&owner), name, i + 1);
                    if let Some(elem) = &vararg_elem {
                        if i + 1 == params.len() {
                            let substituted = subst_type(elem, &class_map);
                            let force = references_any(elem, &class_map) || substituted.is_generic();
                            let pt = subst_type(&substituted, &tmap);
                            for (k, extra) in arg_tys[i..].iter().enumerate() {
                                let ctx = format!(
                                    "{}.{}: argument {}",
                                    name_short(&owner),
                                    name,
                                    i + k + 1
                                );
                                if force {
                                    self.check_assign_strict(extra, &pt, &ctx)?;
                                } else {
                                    self.check_assign(extra, &pt, &ctx)?;
                                }
                            }
                            break;
                        }
                    }
                    if self.check_capture_arg(p, &class_map, a, &ctx)? {
                        continue;
                    }
                    let substituted = subst_type(p, &class_map);
                    let force = references_any(p, &class_map) || substituted.is_generic();
                    let pt = subst_type(&substituted, &tmap);
                    if force {
                        self.check_assign_strict(a, &pt, &ctx)?;
                    } else {
                        self.check_assign(a, &pt, &ctx)?;
                    }
                }
            }
            let ret = sig.ret.as_ref().and_then(|r| {
                parse_type_str(r).map(|t| Ty::Ref(subst_type(&subst_type(&t, &class_map), &tmap)))
            });
            return Ok(ret.unwrap_or(Ty::Unknown));
        }
        Ok(Ty::Unknown)
    }

    fn infer_member(&mut self, obj: &Expr, name: &str) -> Result<Ty, String> {
        // 类名.静态字段
        if let Expr::Var(n) = obj {
            if self.lookup_var(n).is_none() {
                if let Some(def) = self.classes.get(simple_name(n)).cloned() {
                    if let Some(f) = def
                        .fields
                        .iter()
                        .find(|f| f.name == name && f.is_static)
                    {
                        return Ok(Ty::Ref(f.ty.clone()));
                    }
                }
                if self.is_known_class(n) {
                    let owner = self.expand_name(n);
                    if let Some(enc) = java::generic_field(self.env, &owner, name) {
                        if let Some(t) = parse_type_str(&enc) {
                            return Ok(Ty::Ref(t));
                        }
                    }
                }
            }
        }

        let rt = self.infer(obj)?;
        if let Ty::Ref(t) = &rt {
            if name == "length" && t.dims > 0 {
                return Ok(Ty::Prim("int".to_string()));
            }
            if t.dims > 0 {
                return Ok(Ty::Unknown);
            }
            if let Some(def) = self.classes.get(simple_name(&t.raw)).cloned() {
                let map = class_arg_map(&def, &t.args);
                let mut cur = Some(def);
                while let Some(d) = cur {
                    if let Some(f) = d.fields.iter().find(|f| f.name == name) {
                        return Ok(Ty::Ref(subst_type(&f.ty, &map)));
                    }
                    cur = d
                        .super_name
                        .as_ref()
                        .and_then(|s| self.classes.get(simple_name(s)).cloned());
                }
                return Ok(Ty::Unknown);
            }
            let owner = self.expand_name(&t.raw);
            if let Some(enc) = java::generic_field(self.env, &owner, name) {
                if let Some(ft) = parse_type_str(&enc) {
                    let cps = self.java_type_params(&owner).unwrap_or_default();
                    let cmap = java_arg_map(&cps, &t.args);
                    return Ok(Ty::Ref(subst_type(&ft, &cmap)));
                }
            }
        }
        Ok(Ty::Unknown)
    }

    // ------------------------------------------------------------ 泛型方法推断

    fn infer_method_tvars(
        &mut self,
        tparams: &[TypeParamDecl],
        params: &[TypeRef],
        args: &[Ty],
    ) -> HashMap<String, TypeArg> {
        let mut map = HashMap::new();
        if tparams.is_empty() {
            return map;
        }
        let names: HashSet<String> = tparams.iter().map(|p| p.name.clone()).collect();
        for (p, a) in params.iter().zip(args.iter()) {
            if let Some(ar) = self.ty_ref(a) {
                unify(p, &ar, &names, &mut map);
            }
        }
        map
    }

    fn check_type_params_bounds(
        &mut self,
        tparams: &[TypeParamDecl],
        map: &HashMap<String, TypeArg>,
    ) -> Result<(), String> {
        for p in tparams {
            if p.bounds.is_empty() {
                continue;
            }
            if let Some(TypeArg::Concrete(v)) = map.get(&p.name) {
                // 多重边界要求推断出的类型同时满足每个上界。
                for bound in &p.bounds {
                    if let Some(false) = self.assig(v, bound) {
                        return Err(format!(
                            "inferred type {} does not satisfy the bound {} of {}",
                            v.display(),
                            p.name,
                            bound.display()
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- 工具函数

fn simple_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// switch 标签里的常量名：用于判断 enum / boolean 是否穷尽。
fn const_label_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Var(n) => Some(n.clone()),
        Expr::Member(_, n) => Some(n.clone()),
        Expr::Bool(b) => Some(if *b { "true" } else { "false" }.to_string()),
        Expr::Int(v) | Expr::Long(v) => Some(v.to_string()),
        _ => None,
    }
}

fn name_short(name: &str) -> &str {
    simple_name(name)
}

/// 两条路径都赋值才算已赋值。
fn intersect_snapshots(
    a: &[HashMap<String, bool>],
    b: &[HashMap<String, bool>],
) -> Vec<HashMap<String, bool>> {
    a.iter()
        .enumerate()
        .map(|(i, sa)| {
            sa.iter()
                .map(|(k, va)| {
                    let vb = b
                        .get(i)
                        .and_then(|m| m.get(k))
                        .copied()
                        .unwrap_or(true);
                    (k.clone(), *va && vb)
                })
                .collect()
        })
        .collect()
}

fn same_raw(a: &str, b: &str) -> bool {
    a == b || simple_name(a) == simple_name(b)
}

fn is_primitive(name: &str) -> bool {
    matches!(
        name,
        "boolean" | "byte" | "char" | "short" | "int" | "long" | "float" | "double" | "void"
    )
}

fn is_object(name: &str) -> bool {
    matches!(name, "Object" | "java.lang.Object")
}

fn numeric_widens(from: &str, to: &str) -> bool {
    let rank = |n: &str| match n {
        "byte" => 1,
        "short" => 2,
        "char" => 2,
        "int" => 3,
        "long" => 4,
        "float" => 5,
        "double" => 6,
        _ => 0,
    };
    let a = rank(from);
    let b = rank(to);
    a > 0 && b > 0 && a <= b
}

fn boxed_name(prim: &str) -> Option<&'static str> {
    Some(match prim {
        "boolean" => "java.lang.Boolean",
        "byte" => "java.lang.Byte",
        "char" => "java.lang.Character",
        "short" => "java.lang.Short",
        "int" => "java.lang.Integer",
        "long" => "java.lang.Long",
        "float" => "java.lang.Float",
        "double" => "java.lang.Double",
        _ => return None,
    })
}

fn is_string_ty(t: &Ty) -> bool {
    matches!(t, Ty::Ref(r) if simple_name(&r.raw) == "String")
}

fn numeric_result(a: &Ty, b: &Ty) -> Ty {
    let rank = |t: &Ty| match t {
        Ty::Prim(p) => match p.as_str() {
            "double" => 6,
            "float" => 5,
            "long" => 4,
            "int" => 3,
            "short" | "char" => 2,
            "byte" => 1,
            _ => 0,
        },
        _ => 0,
    };
    let r = rank(a).max(rank(b));
    match r {
        6 => Ty::Prim("double".to_string()),
        5 => Ty::Prim("float".to_string()),
        4 => Ty::Prim("long".to_string()),
        3 => Ty::Prim("int".to_string()),
        2 => Ty::Prim("int".to_string()),
        1 => Ty::Prim("int".to_string()),
        _ => Ty::Unknown,
    }
}

fn encoded_raw(t: &TypeRef) -> String {
    let mut s = t.raw.clone();
    for _ in 0..t.dims {
        s.push_str("[]");
    }
    s
}

fn strip_args(t: &TypeRef) -> TypeRef {
    TypeRef {
        raw: t.raw.clone(),
        args: Vec::new(),
        dims: t.dims,
    }
}

fn class_self_type(def: &ClassDef) -> TypeRef {
    TypeRef {
        raw: def.name.clone(),
        args: def
            .type_params
            .iter()
            .map(|p| TypeArg::Concrete(TypeRef::new(p.name.clone())))
            .collect(),
        dims: 0,
    }
}

fn class_arg_map(def: &ClassDef, args: &[TypeArg]) -> HashMap<String, TypeArg> {
    def.type_params
        .iter()
        .zip(args.iter())
        .map(|(p, a)| (p.name.clone(), a.clone()))
        .collect()
}

fn java_arg_map(params: &[TypeParamDecl], args: &[TypeArg]) -> HashMap<String, TypeArg> {
    params
        .iter()
        .zip(args.iter())
        .map(|(p, a)| (p.name.clone(), a.clone()))
        .collect()
}

/// 是否含受限泛型实参；`new List<?>[3]` 是唯一允许的泛型数组。
fn has_bounded_arg(t: &TypeRef) -> bool {
    t.args.iter().any(|a| {
        matches!(a, TypeArg::Concrete(_))
            || matches!(a, TypeArg::Wildcard { bound: Some(_), .. })
    })
}

fn java_tparams(raw: &[(String, Vec<String>)]) -> Vec<TypeParamDecl> {
    raw.iter()
        .map(|(name, bounds)| TypeParamDecl {
            name: name.clone(),
            bounds: bounds.iter().filter_map(|b| parse_type_str(b)).collect(),
        })
        .collect()
}

fn subst_type(t: &TypeRef, map: &HashMap<String, TypeArg>) -> TypeRef {
    if t.args.is_empty() {
        if let Some(TypeArg::Concrete(c)) = map.get(&t.raw) {
            let mut c = c.clone();
            c.dims += t.dims;
            return c;
        }
        return t.clone();
    }
    TypeRef {
        raw: t.raw.clone(),
        args: t.args.iter().map(|a| subst_arg(a, map)).collect(),
        dims: t.dims,
    }
}

fn subst_arg(a: &TypeArg, map: &HashMap<String, TypeArg>) -> TypeArg {
    match a {
        TypeArg::Concrete(t) => TypeArg::Concrete(subst_type(t, map)),
        TypeArg::Wildcard { bound, upper } => TypeArg::Wildcard {
            bound: bound.as_ref().map(|b| subst_type(b, map)),
            upper: *upper,
        },
    }
}

fn references_any(t: &TypeRef, map: &HashMap<String, TypeArg>) -> bool {
    if t.args.is_empty() && map.contains_key(&t.raw) {
        return true;
    }
    t.args.iter().any(|a| match a {
        TypeArg::Concrete(x) => references_any(x, map),
        TypeArg::Wildcard { bound: Some(b), .. } => references_any(b, map),
        _ => false,
    })
}

fn unify(
    param: &TypeRef,
    arg: &TypeRef,
    tvars: &HashSet<String>,
    map: &mut HashMap<String, TypeArg>,
) {
    if param.dims == 0 && param.args.is_empty() && tvars.contains(&param.raw) {
        map.entry(param.raw.clone())
            .or_insert(TypeArg::Concrete(arg.clone()));
        return;
    }
    if param.args.len() == arg.args.len() && !param.args.is_empty() {
        for (p, a) in param.args.iter().zip(arg.args.iter()) {
            if let (TypeArg::Concrete(pt), TypeArg::Concrete(at)) = (p, a) {
                unify(pt, at, tvars, map);
            }
        }
    }
}

fn find_script_ctor(def: &ClassDef, argc: usize) -> Option<Rc<MethodDef>> {
    def.ctors.iter().find(|c| {
        let arity = if c.varargs {
            argc + 1 >= c.params.len()
        } else {
            argc == c.params.len()
        };
        arity
    }).cloned()
}

// ---------------------------------------------------------------- 类型字符串解析

fn split_top_level(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// 解析 JavaBridge 返回的类型字符串。
pub fn parse_type_str(s: &str) -> Option<TypeRef> {
    let mut body = s.trim();
    let mut dims = 0;
    while let Some(stripped) = body.strip_suffix("[]") {
        dims += 1;
        body = stripped.trim_end();
    }
    if body.is_empty() {
        return None;
    }
    if let Some(lt) = body.find('<') {
        if !body.ends_with('>') {
            return None;
        }
        let raw = body[..lt].trim().to_string();
        let inner = &body[lt + 1..body.len() - 1];
        let args: Option<Vec<TypeArg>> = split_top_level(inner)
            .into_iter()
            .map(parse_type_arg_str)
            .collect();
        return Some(TypeRef {
            raw,
            args: args?,
            dims,
        });
    }
    Some(TypeRef {
        raw: body.to_string(),
        args: Vec::new(),
        dims,
    })
}

fn parse_type_arg_str(s: &str) -> Option<TypeArg> {
    let s = s.trim();
    if s == "?" {
        return Some(TypeArg::Wildcard {
            bound: None,
            upper: true,
        });
    }
    if let Some(b) = s.strip_prefix("? extends ") {
        return Some(TypeArg::Wildcard {
            bound: Some(parse_type_str(b)?),
            upper: true,
        });
    }
    if let Some(b) = s.strip_prefix("? super ") {
        return Some(TypeArg::Wildcard {
            bound: Some(parse_type_str(b)?),
            upper: false,
        });
    }
    Some(TypeArg::Concrete(parse_type_str(s)?))
}