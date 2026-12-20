//! 抽象语法树。

use std::rc::Rc;

/// 泛型类型引用：保留原始类型名、泛型实参与数组维度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeRef {
    /// 去掉泛型与数组后的类型名，例如 `java.util.List`、`int`。
    pub raw: String,
    /// 泛型实参；为空表示非泛型或原始类型。
    pub args: Vec<TypeArg>,
    /// 数组维度，`int[][]` 为 2。
    pub dims: usize,
}

/// 泛型实参：具体类型或通配符。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeArg {
    Concrete(TypeRef),
    /// `?` / `? extends X` / `? super X`
    Wildcard {
        bound: Option<TypeRef>,
        upper: bool,
    },
}

impl TypeRef {
    pub fn new(raw: impl Into<String>) -> Self {
        TypeRef {
            raw: raw.into(),
            args: Vec::new(),
            dims: 0,
        }
    }

    pub fn is_generic(&self) -> bool {
        !self.args.is_empty()
    }

    /// 用于错误信息的可读形式。
    pub fn display(&self) -> String {
        let mut s = if self.args.is_empty() {
            self.raw.clone()
        } else {
            let args: Vec<String> = self.args.iter().map(|a| a.display()).collect();
            format!("{}<{}>", self.raw, args.join(", "))
        };
        for _ in 0..self.dims {
            s.push_str("[]");
        }
        s
    }
}

impl TypeArg {
    pub fn display(&self) -> String {
        match self {
            TypeArg::Concrete(t) => t.display(),
            TypeArg::Wildcard { bound, upper } => match bound {
                None => "?".to_string(),
                Some(b) if *upper => format!("? extends {}", b.display()),
                Some(b) => format!("? super {}", b.display()),
            },
        }
    }
}

/// 注解使用：`@Name`、`@Name(value)` 或 `@Name(k = v, ...)`。
#[derive(Debug, Clone)]
pub struct Annotation {
    /// 注解类型名，可能是限定名（`java.lang.Deprecated`）。
    pub name: String,
    /// 元素值；`None` 表示省略元素名（对应 `value`）。
    pub args: Vec<(Option<String>, Expr)>,
}

/// 方法/函数/构造器的形参。
#[derive(Debug, Clone)]
pub struct Param {
    /// 共享的名字：函数每调用一次都要按它建作用域表项，`Rc<str>` 让这一步只增引用计数。
    pub name: Rc<str>,
    /// 类型也共享：函数每调用一次都要把形参类型登记到作用域，`Rc` 让这一步不克隆字符串。
    pub ty: Rc<TypeRef>,
}

/// 类型参数声明，例如 `T extends Number & Comparable<T>`。
#[derive(Debug, Clone)]
pub struct TypeParamDecl {
    pub name: String,
    pub bounds: Vec<TypeRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    ShrU,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Plus,
    Not,
    BitNot,
}

#[derive(Debug, Clone)]
pub enum LambdaBody {
    Expr(Box<Expr>),
    Block(Vec<Stmt>),
}

#[derive(Debug, Clone)]
pub enum Expr {
    Int(i64),
    /// `1L` 形式的 long 字面量
    Long(i64),
    Float(f64),
    /// `1.0f` 形式的 float 字面量，按 f32 精度保存。
    Float32(f32),
    Str(String),
    /// Java 的 `char` 是 16 位无符号，可能是孤立代理项（`'\uD800'`），
    /// 而 Rust 的 `char` 不能表示代理项，所以这里直接存 u16。
    Char(u16),
    Bool(bool),
    Null,
    Var(String),
    ArrayLit(Vec<Expr>),
    Assign(Box<Expr>, Box<Expr>),
    OpAssign(BinOp, Box<Expr>, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    /// 带显式方法类型实参的调用：`Collections.<String>emptyList()`。
    TypedCall {
        callee: Box<Expr>,
        type_args: Vec<TypeRef>,
        args: Vec<Expr>,
    },
    New(TypeRef, Vec<Expr>),
    /// 匿名内部类：`new Base(args) { ... }`，`def` 在运行期补上父类型。
    NewAnon {
        base: TypeRef,
        args: Vec<Expr>,
        def: Box<ClassDef>,
    },
    /// 成员内部类实例化：`outer.new Inner(args)`。
    NewInner {
        outer: Box<Expr>,
        name: String,
        args: Vec<Expr>,
    },
    NewArray {
        elem_type: TypeRef,
        dims: Vec<Option<Expr>>,
        init: Option<Box<Expr>>,
    },
    Member(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Cast(TypeRef, Box<Expr>),
    /// instanceof 类型检查；第三个字段是 Java 16 的模式绑定变量。
    InstanceOf(Box<Expr>, String, Option<String>),
    /// instanceof 记录模式：`x instanceof Point(int a, int b)`（Java 21）。
    InstanceOfPattern(Box<Expr>, Pattern),
    /// switch 表达式（Java 14）：箭头段或冒号段都可以出现在表达式里。
    Switch {
        subject: Box<Expr>,
        sections: Vec<SwitchSection>,
    },
    IncDec {
        target: Box<Expr>,
        delta: i64,
        prefix: bool,
    },
    This,
    Super,
    ClassLit(String),
    Lambda {
        /// 形参带类型：bsh 用它做签名校验和强类型绑定；`(a) -> ...` 这种无类型写法记作 Object。
        params: Vec<Param>,
        /// 闭包求值只克隆这个 `Rc`，不再拷贝整段函数体。
        body: std::rc::Rc<LambdaBody>,
    },
    MethodRef(Box<Expr>, String),
}

#[derive(Debug, Clone)]
pub struct FuncDef {
    pub name: String,
    pub type_params: Vec<TypeParamDecl>,
    pub params: Vec<Param>,
    pub varargs: bool,
    /// 无返回类型声明时为 None。
    pub ret: Option<TypeRef>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub struct Catch {
    pub types: Vec<String>,
    pub var: String,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub name: String,
    pub init: Expr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassKind {
    Class,
    Interface,
    Enum,
    /// `@interface X { ... }` 注解类型声明。
    Annotation,
}

#[derive(Debug, Clone)]
pub struct FieldDef {
    pub name: String,
    pub ty: TypeRef,
    pub is_static: bool,
    pub init: Option<Expr>,
    pub annotations: Vec<Annotation>,
}

/// `{ ... }` 实例初始化块。`after_fields` 是它之前已声明的实例字段数，
/// 用于让字段初始化与实例块按源码顺序交错执行（JLS 8.6）。
#[derive(Debug, Clone)]
pub struct InitBlock {
    pub after_fields: usize,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone)]
pub struct MethodDef {
    pub name: String,
    pub type_params: Vec<TypeParamDecl>,
    pub params: Vec<Param>,
    pub varargs: bool,
    /// 构造器为 None。
    pub ret: Option<TypeRef>,
    pub is_static: bool,
    /// 以 `;` 结尾的抽象方法（接口/抽象类）。
    pub is_abstract: bool,
    pub body: Vec<Stmt>,
    pub annotations: Vec<Annotation>,
}

#[derive(Debug, Clone)]
pub struct EnumConst {
    pub name: String,
    pub args: Vec<Expr>,
    /// 常量匿名类体的简单名（`Color$1` 中的 `1`），无类体时为 None。
    /// 类体本身存放在所属枚举的 `nested` 里，父类指向枚举。
    pub body_class: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClassDef {
    pub name: String,
    pub kind: ClassKind,
    /// 类型的泛型参数，例如 `class Box<T extends Number>`。
    pub type_params: Vec<TypeParamDecl>,
    pub super_name: Option<String>,
    pub interfaces: Vec<String>,
    /// 带泛型实参的父类/接口信息，供类型检查使用。
    pub super_type: Option<TypeRef>,
    pub interface_types: Vec<TypeRef>,
    pub fields: Vec<FieldDef>,
    /// 方法定义在解析后不可变，用 `Rc` 共享，方法查找时克隆为 O(1)。
    pub methods: Vec<Rc<MethodDef>>,
    pub ctors: Vec<Rc<MethodDef>>,
    pub enum_consts: Vec<EnumConst>,
    pub static_init: Vec<Stmt>,
    /// `{ ... }` 实例初始化块，按源码顺序与字段初始化交错执行。
    pub instance_init: Vec<InitBlock>,
    /// record 类型：字段即组件，toString/equals/hashCode 由解释器内建。
    pub is_record: bool,
    pub components: Vec<String>,
    /// record 组件的声明类型，与 components 一一对应。
    pub component_types: Vec<TypeRef>,
    /// sealed 类型及其 permits 列表。
    pub is_sealed: bool,
    pub permits: Vec<String>,
    /// `non-sealed` 子类型。
    pub is_non_sealed: bool,
    /// 是否显式声明 final。
    pub is_final: bool,
    /// 是否静态嵌套类：静态嵌套类不能引用外部类的类型参数。
    pub is_static: bool,
    /// 类体中声明的嵌套类型，运行期按 `Outer$Inner` 注册。
    pub nested: Vec<ClassDef>,
    /// 声明上的注解。
    pub annotations: Vec<Annotation>,
}

#[derive(Debug, Clone)]
pub struct DeclItem {
    pub ty: TypeRef,
    pub name: String,
    pub init: Option<Expr>,
}

/// switch 中的模式（Java 21）。
#[derive(Debug, Clone)]
pub enum Pattern {
    /// `case String s` / record 组件中的 `int x`
    Type {
        type_name: String,
        binding: Option<String>,
    },
    /// `case Point(int x, int y)`，支持嵌套 record 模式
    Record {
        type_name: String,
        components: Vec<Pattern>,
    },
}

#[derive(Debug, Clone)]
pub enum SwitchLabel {
    Expr(Expr),
    Null,
    Pattern(Pattern),
    /// `case null, default`：null 走本段，其余值作为 default 兜底（Java 21）。
    NullDefault,
}

#[derive(Debug, Clone)]
pub enum SwitchSection {
    Case {
        labels: Vec<SwitchLabel>,
        /// `case String s when s.length() > 0` 中的守卫
        guard: Option<Expr>,
        body: Vec<Stmt>,
        /// true 表示 `case X ->`，不穿透。
        arrow: bool,
    },
    Default {
        body: Vec<Stmt>,
        arrow: bool,
    },
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Expr(Expr),
    Decl(Vec<DeclItem>),
    Block(Vec<Stmt>),
    If {
        cond: Expr,
        then_branch: Box<Stmt>,
        else_branch: Option<Box<Stmt>>,
    },
    While {
        cond: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        body: Box<Stmt>,
        cond: Expr,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        /// 更新段：逗号分隔的多个表达式，每轮按顺序求值（Java 允许 `a++, b--`）。
        update: Vec<Expr>,
        body: Box<Stmt>,
    },
    ForEach {
        /// `for (String s : list)` 中声明的元素类型。
        ty: Option<TypeRef>,
        name: String,
        iter: Expr,
        body: Box<Stmt>,
    },
    Return(Option<Expr>),
    Break(Option<String>),
    Continue(Option<String>),
    Try {
        resources: Vec<Resource>,
        body: Box<Stmt>,
        catches: Vec<Catch>,
        finally: Option<Box<Stmt>>,
    },
    Throw(Expr),
    /// `assert cond : message;`，message 可省略。
    Assert {
        cond: Expr,
        message: Option<Expr>,
    },
    /// switch 表达式中的 `yield expr;`
    Yield(Option<Expr>),
    Switch {
        subject: Expr,
        sections: Vec<SwitchSection>,
    },
    Func(std::rc::Rc<FuncDef>),
    Import {
        name: String,
        is_static: bool,
    },
    /// `package a.b.c;` 声明。
    Package(String),
    Class(ClassDef),
    Labeled {
        label: String,
        body: Box<Stmt>,
    },
    /// `synchronized (lock) { ... }`：对锁对象取 JVM 监视器。
    Synchronized {
        lock: Expr,
        body: Box<Stmt>,
    },
}
