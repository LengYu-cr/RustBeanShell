//! 语法分析：把 token 序列转换为 AST（BeanShell 常用语法子集）。

use crate::ast::*;
use crate::lexer::{Tok, Token, P};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 匿名类名后缀，跨多次 eval 保持唯一，避免覆盖旧的匿名类定义。
static ANON_COUNTER: AtomicUsize = AtomicUsize::new(0);

pub fn parse(src: &str) -> Result<Vec<Stmt>, String> {
    Ok(parse_with_lines(src)?.0)
}

/// 解析脚本，同时返回每个顶层语句首个 token 所在的行号（与语句一一对应）。
///
/// AST 节点本身不带位置；这里只给顶层语句记一份起始行，供类型检查错误和
/// 顶层运行期错误定位。函数 / 方法体内的语句没有行号。
pub fn parse_with_lines(
    src: &str,
) -> Result<(Vec<Stmt>, Vec<usize>, std::collections::HashMap<usize, Vec<usize>>), String> {
    let (tokens, cols) = crate::lexer::tokenize_with_cols(src)?;
    // 预先收集脚本里声明的类型名，供「`(foo) x` 是否为强转」判断使用；
    // 强转判断先于类体解析发生，且 Java 允许先用后声明，所以只能整体预扫。
    let class_names = tokens
        .windows(2)
        .filter(|w| {
            matches!(&w[0].tok, Tok::Ident(k) if matches!(k.as_str(), "class" | "interface" | "enum"))
                && matches!(&w[1].tok, Tok::Ident(_))
        })
        .filter_map(|w| match &w[1].tok {
            Tok::Ident(n) => Some(n.clone()),
            _ => None,
        })
        .collect();
    let mut p = Parser {
        tokens,
        pos: 0,
        depth: 0,
        class_names,
        cols,
        block_lines: std::collections::HashMap::new(),
        static_lines_tmp: Vec::new(),
        type_edits: Vec::new(),
        paren_pairs: std::collections::HashMap::new(),
    };
    let mut stmts = Vec::new();
    let mut lines = Vec::new();
    while !p.at_end() {
        lines.push(p.tokens[p.pos].line);
        stmts.push(p.parse_statement()?);
    }
    validate_sealed(&stmts)?;
    let block_lines = std::mem::take(&mut p.block_lines);
    Ok((stmts, lines, block_lines))
}

fn simple_type_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// 一个类型的直接父类/父接口（只取简单名）。
fn direct_supertypes(def: &ClassDef) -> Vec<&str> {
    let mut out = Vec::new();
    if let Some(s) = &def.super_name {
        out.push(simple_type_name(s));
    }
    for i in &def.interfaces {
        out.push(simple_type_name(i));
    }
    out
}

/// 递归收集声明中的所有类型，嵌套类型（`Outer.Inner`）同样受 sealed 规则约束。
fn collect_types<'a>(def: &'a ClassDef, out: &mut Vec<&'a ClassDef>) {
    // 枚举常量匿名类体（`RED { ... }`）在 AST 里是数字命名的嵌套类，
    // 它是编译器合成的隐式 final 类型，不算脚本里显式声明的子类型。
    if !def.name.is_empty() && !def.name.bytes().all(|b| b.is_ascii_digit()) {
        out.push(def);
    }
    for n in &def.nested {
        collect_types(n, out);
    }
}

/// 校验 sealed / permits / non-sealed 的合法性。
fn validate_sealed(stmts: &[Stmt]) -> Result<(), String> {
    let mut defs: Vec<&ClassDef> = Vec::new();
    for s in stmts {
        if let Stmt::Class(d) = s {
            collect_types(d, &mut defs);
        }
    }
    if defs.is_empty() {
        return Ok(());
    }
    let find = |name: &str| defs.iter().copied().find(|d| d.name == name);

    for d in &defs {
        if d.is_sealed && d.is_final {
            return Err(format!("sealed type {} cannot be declared final", d.name));
        }
        if d.is_sealed && d.is_non_sealed {
            return Err(format!("sealed type {} cannot be declared non-sealed", d.name));
        }
        if d.is_non_sealed && d.is_final {
            return Err(format!("non-sealed type {} cannot be declared final", d.name));
        }
    }

    for d in &defs {
        if d.is_sealed {
            // 脚本中声明的直接子类型
            let subs: Vec<&ClassDef> = defs
                .iter()
                .copied()
                .filter(|s| {
                    s.name != d.name
                        && direct_supertypes(s).iter().any(|t| *t == d.name)
                })
                .collect();

            // permits 中的每一项都必须已声明且是直接子类型
            for p in &d.permits {
                let pname = simple_type_name(p);
                let sub = find(pname).ok_or_else(|| {
                    format!(
                        "sealed type {} has a permits entry {} that is not declared in this script",
                        d.name, p
                    )
                })?;
                if !direct_supertypes(sub).iter().any(|t| *t == d.name) {
                    return Err(format!(
                        "{} is not a direct subtype of sealed type {} and cannot appear in permits",
                        sub.name, d.name
                    ));
                }
            }

            // 显式 permits 时，所有脚本内直接子类型都必须在列表中
            if !d.permits.is_empty() {
                for sub in &subs {
                    if !d.permits.iter().any(|p| simple_type_name(p) == sub.name) {
                        return Err(format!(
                            "{} extends/implements sealed type {} but is not permitted by permits",
                            sub.name, d.name
                        ));
                    }
                }
            }

            // 直接子类型必须是 final / sealed / non-sealed（enum 隐式 final）
            for sub in &subs {
                if !(sub.is_final
                    || sub.is_sealed
                    || sub.is_non_sealed
                    || sub.kind == ClassKind::Enum)
                {
                    return Err(format!(
                        "{} extends/implements sealed type {} and must be declared final, sealed or non-sealed",
                        sub.name, d.name
                    ));
                }
            }
        }

        // non-sealed 必须存在 sealed 父类型
        if d.is_non_sealed {
            let has_sealed_parent = direct_supertypes(d)
                .iter()
                .any(|t| find(t).map(|p| p.is_sealed).unwrap_or(false));
            if !has_sealed_parent {
                return Err(format!("non-sealed type {} has no sealed supertype", d.name));
            }
        }
    }
    Ok(())
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// 当前语句 / 表达式 / 类体的嵌套层数。
    ///
    /// 递归下降每层括号约占 7 个栈帧，Android 线程栈通常只有 1MB，
    /// 不设上限时 `print((((…` 这类输入会直接栈溢出并带走整个宿主进程。
    depth: usize,
    /// 脚本里声明的类、接口、枚举的简单名（见 `parse`）。
    class_names: std::collections::HashSet<String>,
    /// `(` 的下标 → 配对 `)` 的下标（None 表示不配对）。见 `matching_paren`。
    paren_pairs: std::collections::HashMap<usize, Option<usize>>,
    /// 每个 token 首字符的列号（与 `tokens` 一一对应）。
    cols: Vec<usize>,
    /// `{ ... }` 语句列表的缓冲区地址 → 列表里每条语句的起始行。
    ///
    /// AST 节点不带位置，函数 / 方法 / lambda 体内的语句用这种方式记行号；
    /// Vec 移动后缓冲区地址不变，所以执行期还能按地址查到。克隆出来的语句列表
    /// 查不到，只是没有行号，不会报错。
    block_lines: std::collections::HashMap<usize, Vec<usize>>,
    /// 当前类体里各个 static 块的语句行号，类体解析完后按拼接地址登记。
    static_lines_tmp: Vec<usize>,
    /// `eat_type_open` / `eat_type_close` 原地拆分 `<<` / `>>` / `>>>` 时改写的
    /// token：下标 → 原始 token。试探性的类型解析失败回退时按它撤销，见 `backtrack`。
    type_edits: Vec<(usize, Tok)>,
}

/// 语句 / 类体的最大嵌套层数。
const MAX_PARSE_DEPTH: usize = 256;
/// 表达式的最大嵌套层数。一层括号要经过 assignment → ternary → binary → unary →
/// postfix → primary 整条链，约 15–20 个栈帧，1MB 线程栈撑不到 256 层。
const MAX_EXPR_DEPTH: usize = 128;

const MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "transient",
    "volatile",
    "strictfp",
    "default",
    "sealed",
];

const PRIMITIVES: &[&str] = &[
    "boolean", "byte", "char", "short", "int", "long", "float", "double", "void",
];

fn is_primitive(name: &str) -> bool {
    PRIMITIVES.contains(&name)
}

/// 判断一个名字看起来是否像类型：基本类型或末段首字母大写。
fn looks_like_type(name: &str) -> bool {
    if is_primitive(name) {
        return true;
    }
    let last = name.rsplit('.').next().unwrap_or(name);
    last.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
}

fn can_start_expr(t: &Tok) -> bool {
    match t {
        Tok::Ident(_)
        | Tok::Int(_)
        | Tok::Long(_)
        | Tok::Float(_)
        | Tok::Float32(_)
        | Tok::Str(_)
        | Tok::Char(_) => true,
        Tok::P(P::LParen)
        | Tok::P(P::Not)
        | Tok::P(P::Tilde)
        | Tok::P(P::Minus)
        | Tok::P(P::Plus)
        | Tok::P(P::Inc)
        | Tok::P(P::Dec)
        | Tok::P(P::LBrace) => true,
        _ => false,
    }
}

impl Parser {
    fn enter(&mut self) -> Result<(), String> {
        self.enter_limit(MAX_PARSE_DEPTH)
    }

    fn enter_limit(&mut self, limit: usize) -> Result<(), String> {
        self.depth += 1;
        if self.depth > limit {
            // 报错后保持计数平衡。
            self.depth -= 1;
            return Err("expression nesting too deep".to_string());
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn at_end(&self) -> bool {
        matches!(self.peek(), Tok::Eof)
    }

    fn tok_at(&self, k: usize) -> &Tok {
        match self.tokens.get(k) {
            Some(t) => &t.tok,
            None => &Tok::Eof,
        }
    }

    fn peek(&self) -> &Tok {
        self.peek_at(0)
    }

    fn peek_at(&self, n: usize) -> &Tok {
        self.tok_at(self.pos + n)
    }

    fn line(&self) -> usize {
        self.tokens
            .get(self.pos)
            .map(|t| t.line)
            .unwrap_or_else(|| self.tokens.last().map(|t| t.line).unwrap_or(1))
    }

    /// 解析错误的位置：`line` 是 token 所在行，`col` 是 token 首字符的列（从 1 起）。
    fn err(&self, msg: impl Into<String>) -> String {
        let line = self.line();
        match self.cols.get(self.pos) {
            Some(col) => format!("Parse error at line {line} col {col}: {}", msg.into()),
            None => format!("Parse error at line {line}: {}", msg.into()),
        }
    }

    fn advance(&mut self) -> Tok {
        let t = self
            .tokens
            .get(self.pos)
            .map(|t| t.tok.clone())
            .unwrap_or(Tok::Eof);
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn check(&self, p: P) -> bool {
        matches!(self.peek(), Tok::P(x) if *x == p)
    }

    fn eat(&mut self, p: P) -> bool {
        if self.check(p) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, p: P) -> Result<(), String> {
        if self.eat(p) {
            Ok(())
        } else if p == P::Semi && self.at_end() {
            // 脚本末尾的表达式 / 声明可以不带分号（BeanShell 的 eval("1 + 2") 依赖这一点）。
            Ok(())
        } else {
            Err(self.err(format!("expected {:?}, found {:?}", p, self.peek())))
        }
    }

    fn expect_ident(&mut self) -> Result<String, String> {
        if let Tok::Ident(name) = self.peek().clone() {
            self.pos += 1;
            Ok(name)
        } else {
            Err(self.err(format!("expected identifier, found {:?}", self.peek())))
        }
    }

    fn is_ident(&self, word: &str) -> bool {
        matches!(self.peek(), Tok::Ident(n) if n == word)
    }

    fn eat_ident(&mut self, word: &str) -> bool {
        if self.is_ident(word) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_modifiers(&mut self) {
        loop {
            // `non-sealed` 由三个 token 组成
            if self.is_ident("non")
                && matches!(self.peek_at(1), Tok::P(P::Minus))
                && matches!(self.peek_at(2), Tok::Ident(n) if n == "sealed")
            {
                self.pos += 3;
                continue;
            }
            let is_mod = matches!(self.peek(), Tok::Ident(n) if MODIFIERS.contains(&n.as_str()));
            if is_mod {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// 跳过 `@Annotation(...)`。
    fn skip_annotations(&mut self) {
        while self.check(P::At) {
            self.pos += 1;
            if !matches!(self.peek(), Tok::Ident(_)) {
                break;
            }
            self.pos += 1;
            while self.check(P::Dot) && matches!(self.peek_at(1), Tok::Ident(_)) {
                self.pos += 2;
            }
            if self.check(P::LParen) {
                let mut depth = 0usize;
                while !self.at_end() {
                    match self.advance() {
                        Tok::P(P::LParen) => depth += 1,
                        Tok::P(P::RParen) => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// 解析并保留 `@Annotation(...)` 列表。
    fn parse_annotations(&mut self) -> Result<Vec<Annotation>, String> {
        let mut out = Vec::new();
        while self.check(P::At) {
            self.pos += 1;
            let mut name = self.expect_ident()?;
            while self.check(P::Dot) && matches!(self.peek_at(1), Tok::Ident(_)) {
                self.pos += 1;
                name.push('.');
                name.push_str(&self.expect_ident()?);
            }
            let mut args = Vec::new();
            if self.eat(P::LParen) {
                if !self.check(P::RParen) {
                    loop {
                        // 元素名可以省略：`@A(1)` 等价于 `@A(value = 1)`。
                        let key = if matches!(self.peek(), Tok::Ident(_))
                            && matches!(self.peek_at(1), Tok::P(P::Assign))
                        {
                            let k = self.expect_ident()?;
                            self.pos += 1; // =
                            Some(k)
                        } else {
                            None
                        };
                        let v = self.parse_assignment()?;
                        args.push((key, v));
                        if !self.eat(P::Comma) {
                            break;
                        }
                    }
                }
                self.expect(P::RParen)?;
            }
            out.push(Annotation { name, args });
        }
        Ok(out)
    }

    /// 从绝对下标处扫描一个类型，返回类型结束后的绝对下标。
    fn scan_type_from(&self, mut k: usize) -> Option<usize> {
        if !matches!(self.tok_at(k), Tok::Ident(_)) {
            return None;
        }
        k += 1;
        while matches!(self.tok_at(k), Tok::P(P::Dot)) && matches!(self.tok_at(k + 1), Tok::Ident(_)) {
            k += 2;
        }
        if matches!(self.tok_at(k), Tok::P(P::Lt)) {
            let mut depth = 1i32;
            k += 1;
            while depth > 0 {
                match self.tok_at(k) {
                    Tok::Eof => return None,
                    Tok::P(P::Lt) => {
                        depth += 1;
                        k += 1;
                    }
                    Tok::P(P::Shl) => {
                        depth += 2;
                        k += 1;
                    }
                    Tok::P(P::Gt) => {
                        depth -= 1;
                        k += 1;
                    }
                    Tok::P(P::Shr) => {
                        depth -= 2;
                        k += 1;
                    }
                    Tok::P(P::ShrU) => {
                        depth -= 3;
                        k += 1;
                    }
                    _ => k += 1,
                }
            }
        }
        while matches!(self.tok_at(k), Tok::P(P::LBracket))
            && matches!(self.tok_at(k + 1), Tok::P(P::RBracket))
        {
            k += 2;
        }
        Some(k)
    }

    fn skip_brackets(&mut self) -> usize {
        let mut count = 0;
        while matches!(self.peek_at(count), Tok::P(P::LBracket))
            && matches!(self.peek_at(count + 1), Tok::P(P::RBracket))
        {
            count += 2;
        }
        count
    }

    /// 解析类型名（去掉泛型参数，保留数组维度）。
    fn parse_type_name(&mut self) -> Result<String, String> {
        let start = self.pos;
        let end = self
            .scan_type_from(start)
            .ok_or_else(|| self.err("expected type name"))?;
        let mut name = String::new();
        let mut k = start;
        while k < end {
            match self.tok_at(k) {
                Tok::Ident(s) => {
                    name.push_str(s);
                    k += 1;
                }
                Tok::P(P::Dot) => {
                    name.push('.');
                    k += 1;
                }
                // 数组维度必须保留：`instanceof int[][]` 靠它区分 `int[]` 与 `int[][]`。
                Tok::P(P::LBracket) => {
                    name.push_str("[]");
                    k += 2;
                }
                _ => k += 1,
            }
        }
        if name.is_empty() {
            return Err(self.err("expected type name"));
        }
        self.pos = end;
        Ok(name)
    }

    /// 消费一个泛型开括号（`<<` 会被拆开）。
    fn eat_type_open(&mut self) -> bool {
        match self.peek() {
            Tok::P(P::Lt) => {
                self.pos += 1;
                true
            }
            Tok::P(P::Shl) => {
                self.split_type_tok(self.pos, Tok::P(P::Lt));
                true
            }
            _ => false,
        }
    }

    /// 把下标 `k` 的 token 原地改成 `to`，并记下原值供回退。
    fn split_type_tok(&mut self, k: usize, to: Tok) {
        let old = std::mem::replace(&mut self.tokens[k].tok, to);
        self.type_edits.push((k, old));
    }

    /// 回退到 `pos`，并撤销 `keep` 之后对 token 流的原地改写。
    fn backtrack(&mut self, pos: usize, keep: usize) {
        while self.type_edits.len() > keep {
            let (k, old) = self.type_edits.pop().unwrap();
            self.tokens[k].tok = old;
        }
        self.pos = pos;
    }

    /// 消费一个泛型闭括号（`>>` / `>>>` 会被拆开）。
    fn eat_type_close(&mut self) -> bool {
        match self.peek() {
            Tok::P(P::Gt) => {
                self.pos += 1;
                true
            }
            Tok::P(P::Shr) => {
                self.split_type_tok(self.pos, Tok::P(P::Gt));
                true
            }
            Tok::P(P::ShrU) => {
                self.split_type_tok(self.pos, Tok::P(P::Shr));
                true
            }
            _ => false,
        }
    }

    /// 解析完整类型：保留泛型实参与数组维度。
    fn parse_type(&mut self) -> Result<TypeRef, String> {
        // `List<List<List<…>>>` 经泛型参数递归，计入深度预算。
        self.enter_limit(MAX_PARSE_DEPTH)?;
        let r = self.parse_type_with_dims();
        self.leave();
        r
    }

    fn parse_type_with_dims(&mut self) -> Result<TypeRef, String> {
        let mut t = self.parse_type_without_dims()?;
        let brackets = self.skip_brackets();
        self.pos += brackets;
        t.dims += brackets / 2;
        Ok(t)
    }

    /// 解析不含数组后缀的类型（`new int[5]` 使用）。
    fn parse_type_without_dims(&mut self) -> Result<TypeRef, String> {
        let mut raw = self.expect_ident()?;
        while self.check(P::Dot) && matches!(self.peek_at(1), Tok::Ident(_)) {
            self.pos += 1;
            raw.push('.');
            raw.push_str(&self.expect_ident()?);
        }
        let mut args = Vec::new();
        if self.eat_type_open() {
            if !self.eat_type_close() {
                loop {
                    args.push(self.parse_type_arg()?);
                    if self.eat(P::Comma) {
                        continue;
                    }
                    break;
                }
                if !self.eat_type_close() {
                    return Err(self.err("unclosed generic argument list"));
                }
            }
        }
        Ok(TypeRef {
            raw,
            args,
            dims: 0,
        })
    }

    fn parse_type_arg(&mut self) -> Result<TypeArg, String> {
        if self.eat(P::Question) {
            let mut bound = None;
            let mut upper = true;
            if self.eat_ident("extends") {
                bound = Some(self.parse_type()?);
            } else if self.eat_ident("super") {
                upper = false;
                bound = Some(self.parse_type()?);
            }
            return Ok(TypeArg::Wildcard { bound, upper });
        }
        Ok(TypeArg::Concrete(self.parse_type()?))
    }

    /// 解析 `<T extends A & B, U>` 形式的类型参数列表。
    fn parse_type_params(&mut self) -> Result<Vec<TypeParamDecl>, String> {
        let mut out = Vec::new();
        if !self.eat_type_open() {
            return Ok(out);
        }
        loop {
            let name = self.expect_ident()?;
            let mut bounds = Vec::new();
            if self.eat_ident("extends") {
                loop {
                    bounds.push(self.parse_type()?);
                    if !self.eat(P::Amp) {
                        break;
                    }
                }
            }
            out.push(TypeParamDecl { name, bounds });
            if self.eat(P::Comma) {
                continue;
            }
            break;
        }
        if !self.eat_type_close() {
            return Err(self.err("unclosed type parameter list"));
        }
        Ok(out)
    }

    /// 判断是否是变量声明（类型名 + 变量名），支持 `int[] a` / 泛型 / `final int a`。
    fn is_decl_start(&self) -> bool {
        // `new Foo(...)` 会被扫描成「类型 new + 名字 Foo」，必须排除。
        if self.is_ident("new") {
            return false;
        }
        let mut k = self.pos;
        while matches!(self.tok_at(k), Tok::Ident(n) if MODIFIERS.contains(&n.as_str())) {
            k += 1;
        }
        match self.scan_type_from(k) {
            Some(end) => matches!(self.tok_at(end), Tok::Ident(_)),
            None => false,
        }
    }

    /// 判断是否是“无返回类型”的方法定义：name(...) { ... }
    fn looks_like_untyped_func(&self) -> bool {
        if !matches!(self.peek(), Tok::Ident(_)) {
            return false;
        }
        if !matches!(self.peek_at(1), Tok::P(P::LParen)) {
            return false;
        }
        let mut depth = 0usize;
        let mut k = 1usize;
        loop {
            match self.peek_at(k) {
                Tok::P(P::LParen) => depth += 1,
                Tok::P(P::RParen) => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(self.peek_at(k + 1), Tok::P(P::LBrace));
                    }
                }
                Tok::Eof => return false,
                _ => {}
            }
            k += 1;
            if k > 4096 {
                return false;
            }
        }
    }

    fn parse_statement(&mut self) -> Result<Stmt, String> {
        self.enter()?;
        let r = self.parse_statement_inner();
        self.leave();
        r
    }

    fn parse_statement_inner(&mut self) -> Result<Stmt, String> {
        if self.eat(P::Semi) {
            return Ok(Stmt::Block(Vec::new()));
        }
        if self.check(P::LBrace) {
            let stmts = self.parse_block_stmts()?;
            return Ok(Stmt::Block(stmts));
        }
        // import ...
        if self.is_ident("import") {
            self.pos += 1;
            let is_static = self.eat_ident("static");
            let mut name = String::new();
            while !self.check(P::Semi) && !self.at_end() {
                match self.advance() {
                    Tok::Ident(s) => name.push_str(&s),
                    Tok::P(P::Dot) => name.push('.'),
                    Tok::P(P::Star) => name.push('*'),
                    _ => {}
                }
            }
            self.expect(P::Semi)?;
            return Ok(Stmt::Import { name, is_static });
        }
        if self.is_ident("package") {
            self.pos += 1;
            let mut name = self.expect_ident()?;
            while self.eat(P::Dot) {
                name.push('.');
                name.push_str(&self.expect_ident()?);
            }
            self.expect(P::Semi)?;
            return Ok(Stmt::Package(name));
        }
        // module-info：解析后忽略（Android 上没有模块语义）
        let module_kw = if self.is_ident("open")
            && matches!(self.peek_at(1), Tok::Ident(s) if s == "module")
        {
            2
        } else if self.is_ident("module")
            && matches!(self.peek_at(1), Tok::Ident(_) | Tok::P(P::Minus))
        {
            1
        } else {
            0
        };
        if module_kw > 0 {
            self.pos += module_kw;
            let mut depth = 0usize;
            let mut opened = false;
            while !self.at_end() {
                if self.check(P::LBrace) {
                    depth += 1;
                    opened = true;
                    self.pos += 1;
                } else if self.check(P::RBrace) {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        break;
                    }
                } else if !opened && self.check(P::Semi) {
                    self.pos += 1;
                    break;
                } else {
                    self.pos += 1;
                }
            }
            if opened && depth != 0 {
                return Err(self.err("unbalanced braces in module-info"));
            }
            self.eat(P::Semi);
            return Ok(Stmt::Block(Vec::new()));
        }
        // synchronized (expr) { ... } —— 对锁对象取 JVM 监视器
        if self.is_ident("synchronized") && matches!(self.peek_at(1), Tok::P(P::LParen)) {
            self.pos += 1;
            self.expect(P::LParen)?;
            let lock = self.parse_expr()?;
            self.expect(P::RParen)?;
            let body = Box::new(self.parse_statement()?);
            return Ok(Stmt::Synchronized { lock, body });
        }
        // 标签语句：label: stmt
        if let Tok::Ident(name) = self.peek().clone() {
            if matches!(self.peek_at(1), Tok::P(P::Colon))
                && !matches!(name.as_str(), "case" | "default")
            {
                self.pos += 2;
                let body = Box::new(self.parse_statement()?);
                return Ok(Stmt::Labeled {
                    label: name,
                    body,
                });
            }
        }

        // 注解类型声明：`@interface X { ... }`
        if self.check(P::At) && matches!(self.peek_at(1), Tok::Ident(n) if n == "interface") {
            self.pos += 1; // `@`，`parse_class` 再吃掉 `interface`
            let mods = self.parse_modifiers();
            return self.parse_class(ClassKind::Annotation, &mods, Vec::new());
        }
        let mut annots = self.parse_annotations()?;
        let mods = self.parse_modifiers();
        annots.extend(self.parse_annotations()?);

        if self.is_ident("record") && matches!(self.peek_at(1), Tok::Ident(_)) {
            return self.parse_record(&mods, annots);
        }
        if self.is_ident("class") {
            return self.parse_class(ClassKind::Class, &mods, annots);
        }
        if self.is_ident("interface") {
            return self.parse_class(ClassKind::Interface, &mods, annots);
        }
        if self.is_ident("enum") {
            return self.parse_class(ClassKind::Enum, &mods, annots);
        }

        if self.is_ident("if") {
            return self.parse_if();
        }
        if self.is_ident("while") {
            self.pos += 1;
            self.expect(P::LParen)?;
            let cond = self.parse_expr()?;
            self.expect(P::RParen)?;
            let body = Box::new(self.parse_statement()?);
            return Ok(Stmt::While { cond, body });
        }
        if self.is_ident("do") {
            self.pos += 1;
            let body = Box::new(self.parse_statement()?);
            if !self.eat_ident("while") {
                return Err(self.err("missing while in do statement"));
            }
            self.expect(P::LParen)?;
            let cond = self.parse_expr()?;
            self.expect(P::RParen)?;
            self.expect(P::Semi)?;
            return Ok(Stmt::DoWhile { body, cond });
        }
        if self.is_ident("for") {
            return self.parse_for();
        }
        if self.is_ident("switch") {
            return self.parse_switch();
        }
        if self.is_ident("return") {
            self.pos += 1;
            let expr = if self.check(P::Semi) {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(P::Semi)?;
            return Ok(Stmt::Return(expr));
        }
        if self.is_ident("break") {
            self.pos += 1;
            let label = if let Tok::Ident(n) = self.peek().clone() {
                self.pos += 1;
                Some(n)
            } else {
                None
            };
            self.expect(P::Semi)?;
            return Ok(Stmt::Break(label));
        }
        if self.is_ident("continue") {
            self.pos += 1;
            let label = if let Tok::Ident(n) = self.peek().clone() {
                self.pos += 1;
                Some(n)
            } else {
                None
            };
            self.expect(P::Semi)?;
            return Ok(Stmt::Continue(label));
        }
        if self.is_ident("try") {
            return self.parse_try();
        }
        if self.is_ident("throw") {
            self.pos += 1;
            let expr = self.parse_expr()?;
            self.expect(P::Semi)?;
            return Ok(Stmt::Throw(expr));
        }
        if self.is_ident("assert") {
            self.pos += 1;
            let cond = self.parse_expr()?;
            let message = if self.eat(P::Colon) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(P::Semi)?;
            return Ok(Stmt::Assert { cond, message });
        }
        // `yield` 是上下文关键字：`yield(1);` / `yield = 1;` 里的 yield 是普通名字。
        // `yield (1);` 中间有空格时是 yield 语句（与 Java 一致）。
        let yield_paren = match self.tokens.get(self.pos + 1) {
            Some(t) => matches!(t.tok, Tok::P(P::LParen)) && !t.ws_before,
            None => false,
        };
        if self.is_ident("yield") && !yield_paren && !self.next_is_assign() {
            self.pos += 1;
            let expr = if self.check(P::Semi) {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(P::Semi)?;
            return Ok(Stmt::Yield(expr));
        }
        if self.check(P::Lt) {
            let tps = self.parse_type_params()?;
            if self.is_decl_start() {
                return self.parse_decl(true, tps);
            }
            if self.looks_like_untyped_func() {
                return self.parse_func(tps);
            }
            return Err(self.err("expected method or field declaration after type parameters"));
        }
        if self.is_decl_start() {
            let decl_start = self.pos;
            let edits = self.type_edits.len();
            match self.parse_decl(true, Vec::new()) {
                Ok(s) => return Ok(s),
                // `a < b && c > d;` 会被误判成泛型声明 `a<b && c> d`。
                // 仅当解析以「泛型实参表没闭合」失败时才退回去按表达式语句解析，
                // 其它声明错误照常上报，避免把真正的笔误吞成更费解的报错。
                // `a < b >> c;` 的实参表能闭合（`>>` 被拆成一个 `>`），但紧接着
                // 就在剩下的 `>` 上报错：出错位置正好是被拆分的 token，同样回退。
                Err(e) if e.contains("unclosed generic argument list") => {
                    self.backtrack(decl_start, edits)
                }
                Err(_) if self.type_edits.last().map_or(false, |(k, _)| *k == self.pos) => {
                    self.backtrack(decl_start, edits)
                }
                Err(e) => return Err(e),
            }
        }
        if self.looks_like_untyped_func() {
            return self.parse_func(Vec::new());
        }

        let expr = self.parse_expr()?;
        self.expect(P::Semi)?;
        Ok(Stmt::Expr(expr))
    }

    fn parse_if(&mut self) -> Result<Stmt, String> {
        self.pos += 1; // if
        self.expect(P::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(P::RParen)?;
        let then_branch = Box::new(self.parse_statement()?);
        let else_branch = if self.eat_ident("else") {
            Some(Box::new(self.parse_statement()?))
        } else {
            None
        };
        Ok(Stmt::If {
            cond,
            then_branch,
            else_branch,
        })
    }

    fn parse_switch(&mut self) -> Result<Stmt, String> {
        let (subject, sections) = self.parse_switch_core()?;
        Ok(Stmt::Switch { subject, sections })
    }

    /// 解析 `switch (expr) { ... }`，同时供语句与表达式两种形态使用。
    fn parse_switch_core(&mut self) -> Result<(Expr, Vec<SwitchSection>), String> {
        self.pos += 1; // switch
        self.expect(P::LParen)?;
        let subject = self.parse_expr()?;
        self.expect(P::RParen)?;
        self.expect(P::LBrace)?;
        let mut sections = Vec::new();
        while !self.check(P::RBrace) && !self.at_end() {
            if self.eat_ident("case") {
                let labels = self.parse_case_labels()?;
                let guard = if self.eat_ident("when") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                if self.eat(P::Arrow) {
                    let body = self.parse_arrow_body()?;
                    sections.push(SwitchSection::Case {
                        labels,
                        guard,
                        body,
                        arrow: true,
                    });
                } else {
                    self.expect(P::Colon)?;
                    let body = self.parse_switch_body()?;
                    sections.push(SwitchSection::Case {
                        labels,
                        guard,
                        body,
                        arrow: false,
                    });
                }
            } else if self.eat_ident("default") {
                if self.eat(P::Arrow) {
                    let body = self.parse_arrow_body()?;
                    sections.push(SwitchSection::Default { body, arrow: true });
                } else {
                    self.expect(P::Colon)?;
                    let body = self.parse_switch_body()?;
                    sections.push(SwitchSection::Default { body, arrow: false });
                }
            } else {
                return Err(self.err("only case or default allowed in switch"));
            }
        }
        self.expect(P::RBrace)?;
        Ok((subject, sections))
    }

    /// 解析 case 标签列表（常量、null、类型模式、record 模式、`null, default`）。
    fn parse_case_labels(&mut self) -> Result<Vec<SwitchLabel>, String> {
        let mut labels = Vec::new();
        loop {
            labels.push(self.parse_case_label()?);
            if !self.eat(P::Comma) {
                break;
            }
        }
        if labels
            .iter()
            .any(|l| matches!(l, SwitchLabel::NullDefault))
        {
            let n = labels.len();
            let ok = n >= 2
                && matches!(labels.last(), Some(SwitchLabel::NullDefault))
                && matches!(labels.get(n - 2), Some(SwitchLabel::Null));
            if !ok {
                return Err(self.err("`default` must be the last label of `case null, default`"));
            }
        }
        Ok(labels)
    }

    fn parse_case_label(&mut self) -> Result<SwitchLabel, String> {
        // case null, default 中的 default
        if self.is_ident("default") {
            self.pos += 1;
            return Ok(SwitchLabel::NullDefault);
        }
        // case null
        if self.is_ident("null") && !matches!(self.peek_at(1), Tok::P(P::Dot)) {
            self.pos += 1;
            return Ok(SwitchLabel::Null);
        }
        if let Some(k) = self.scan_type_from(self.pos) {
            // 类型模式：`case String s`
            if matches!(self.tok_at(k), Tok::Ident(_)) {
                let type_name = self.parse_type_name()?;
                let binding = self.expect_ident()?;
                return Ok(SwitchLabel::Pattern(Pattern::Type {
                    type_name,
                    binding: Some(binding),
                }));
            }
            // record 模式：`case Point(int x, int y)`
            if matches!(self.tok_at(k), Tok::P(P::LParen)) {
                let type_name = self.parse_type_name()?;
                if looks_like_type(&type_name) {
                    let components = self.parse_record_pattern_components()?;
                    return Ok(SwitchLabel::Pattern(Pattern::Record {
                        type_name,
                        components,
                    }));
                }
                return Err(self.err("record pattern must start with a capitalized type name"));
            }
        }
        Ok(SwitchLabel::Expr(self.parse_expr()?))
    }

    fn parse_record_pattern_components(&mut self) -> Result<Vec<Pattern>, String> {
        self.expect(P::LParen)?;
        let mut comps = Vec::new();
        if !self.check(P::RParen) {
            loop {
                comps.push(self.parse_pattern_component()?);
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        self.expect(P::RParen)?;
        Ok(comps)
    }

    fn parse_pattern_component(&mut self) -> Result<Pattern, String> {
        if let Some(k) = self.scan_type_from(self.pos) {
            if matches!(self.tok_at(k), Tok::P(P::LParen)) {
                let type_name = self.parse_type_name()?;
                let components = self.parse_record_pattern_components()?;
                return Ok(Pattern::Record {
                    type_name,
                    components,
                });
            }
            if matches!(self.tok_at(k), Tok::Ident(_)) {
                let type_name = self.parse_type_name()?;
                let binding = self.expect_ident()?;
                return Ok(Pattern::Type {
                    type_name,
                    binding: Some(binding),
                });
            }
        }
        Err(self.err("record pattern component requires a type and variable name, or a nested record pattern"))
    }

    /// 箭头段的体：块、`throw ...;` 或单个表达式语句。
    fn parse_arrow_body(&mut self) -> Result<Vec<Stmt>, String> {
        if self.check(P::LBrace) {
            return self.parse_block_stmts();
        }
        if self.is_ident("throw") {
            let s = self.parse_statement()?;
            return Ok(vec![s]);
        }
        // 与 Java 一致：箭头后只能是表达式、块或 throw，单独一个 `;` 不合法
        // （冒号形式 `case 1: ;` 才允许空语句）。
        if self.check(P::Semi) {
            return Err(self.err(
                "unexpected statement in case: expected an expression, block or throw statement after '->'",
            ));
        }
        let e = self.parse_expr()?;
        self.expect(P::Semi)?;
        Ok(vec![Stmt::Expr(e)])
    }

    fn parse_switch_body(&mut self) -> Result<Vec<Stmt>, String> {
        let mut stmts = Vec::new();
        while !self.check(P::RBrace)
            && !self.at_end()
            && !self.is_ident("case")
            && !self.is_ident("default")
        {
            stmts.push(self.parse_statement()?);
        }
        Ok(stmts)
    }

    fn parse_for(&mut self) -> Result<Stmt, String> {
        self.pos += 1; // for
        self.expect(P::LParen)?;

        // 空初始化
        if self.eat(P::Semi) {
            let cond = if self.check(P::Semi) {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(P::Semi)?;
            let update = self.parse_for_update()?;
            self.expect(P::RParen)?;
            let body = Box::new(self.parse_statement()?);
            return Ok(Stmt::For {
                init: None,
                cond,
                update,
                body,
            });
        }

        // 声明式：for (int i = 0; ...) / for (int i = 0, j = 2; ...) / for (final Map<K, V> e : map)
        if self.is_decl_start() {
            self.skip_annotations();
            self.skip_modifiers();
            let ty_start = self.pos;
            let edits = self.type_edits.len();
            let mut elem_ty = self.parse_type()?;
            let name = self.expect_ident()?;
            let brackets = self.skip_brackets();
            self.pos += brackets;
            elem_ty.dims += brackets / 2;
            if self.check(P::Colon) {
                self.expect(P::Colon)?;
                let iter = self.parse_expr()?;
                self.expect(P::RParen)?;
                let body = Box::new(self.parse_statement()?);
                return Ok(Stmt::ForEach {
                    ty: Some(elem_ty),
                    name,
                    iter,
                    body,
                });
            }
            self.backtrack(ty_start, edits);
            let init = self.parse_decl(false, Vec::new())?;
            self.expect(P::Semi)?;
            let cond = if self.check(P::Semi) {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(P::Semi)?;
            let update = self.parse_for_update()?;
            self.expect(P::RParen)?;
            let body = Box::new(self.parse_statement()?);
            return Ok(Stmt::For {
                init: Some(Box::new(init)),
                cond,
                update,
                body,
            });
        }

        // 无类型初始化：`for (a = 0; ...)`，或逗号分隔的多个表达式 `for (a = 0, b = 10; ...)`。
        let init_expr = self.parse_expr()?;
        if self.check(P::Colon) {
            let name = match &init_expr {
                Expr::Var(n) => n.clone(),
                _ => return Err(self.err("for-each needs a simple variable name")),
            };
            self.expect(P::Colon)?;
            let iter = self.parse_expr()?;
            self.expect(P::RParen)?;
            let body = Box::new(self.parse_statement()?);
            return Ok(Stmt::ForEach {
                ty: None,
                name,
                iter,
                body,
            });
        }
        let mut init_stmts = vec![Stmt::Expr(init_expr)];
        while self.eat(P::Comma) {
            init_stmts.push(Stmt::Expr(self.parse_expr()?));
        }
        self.expect(P::Semi)?;
        let cond = if self.check(P::Semi) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(P::Semi)?;
        let update = self.parse_for_update()?;
        self.expect(P::RParen)?;
        let body = Box::new(self.parse_statement()?);
        Ok(Stmt::For {
            init: Some(Box::new(Stmt::Block(init_stmts))),
            cond,
            update,
            body,
        })
    }

    /// `for` 的更新段：逗号分隔的多个表达式，每轮按顺序求值。
    fn parse_for_update(&mut self) -> Result<Vec<Expr>, String> {
        let mut list = Vec::new();
        if self.check(P::RParen) {
            return Ok(list);
        }
        loop {
            list.push(self.parse_expr()?);
            if !self.eat(P::Comma) {
                break;
            }
        }
        Ok(list)
    }

    fn parse_try(&mut self) -> Result<Stmt, String> {
        self.pos += 1; // try
        let mut resources = Vec::new();
        if self.eat(P::LParen) {
            loop {
                if self.check(P::RParen) {
                    break;
                }
                self.skip_annotations();
                self.skip_modifiers();
                let (name, init) = match self.scan_type_from(self.pos) {
                    Some(k) if matches!(self.tok_at(k), Tok::Ident(_)) => {
                        self.pos = k;
                        let name = self.expect_ident()?;
                        self.pos += self.skip_brackets();
                        self.expect(P::Assign)?;
                        let init = self.parse_assignment()?;
                        (name, init)
                    }
                    _ => {
                        let name = self.expect_ident()?;
                        let init = Expr::Var(name.clone());
                        (name, init)
                    }
                };
                resources.push(Resource { name, init });
                if !self.eat(P::Semi) {
                    break;
                }
            }
            self.expect(P::RParen)?;
        }
        let body = Box::new(Stmt::Block(self.parse_block_stmts()?));
        let mut catches = Vec::new();
        while self.is_ident("catch") {
            self.pos += 1;
            self.expect(P::LParen)?;
            self.skip_modifiers();
            // BeanShell 允许省略异常类型：catch (e) { ... }（等价于 catch (Throwable e)）
            if matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::P(P::RParen)) {
                let var = self.expect_ident()?;
                self.expect(P::RParen)?;
                let stmts = self.parse_block_stmts()?;
                catches.push(Catch {
                    types: Vec::new(),
                    var,
                    body: stmts,
                });
                continue;
            }
            let mut types = vec![self.parse_type_name()?];
            while self.eat(P::Pipe) {
                types.push(self.parse_type_name()?);
            }
            let var = self.expect_ident()?;
            self.expect(P::RParen)?;
            let stmts = self.parse_block_stmts()?;
            catches.push(Catch {
                types,
                var,
                body: stmts,
            });
        }
        let finally = if self.eat_ident("finally") {
            Some(Box::new(Stmt::Block(self.parse_block_stmts()?)))
        } else {
            None
        };
        // Java 9 起允许纯资源 try（资源隐式关闭）。
        if catches.is_empty() && finally.is_none() && resources.is_empty() {
            return Err(self.err("missing catch or finally after try"));
        }
        Ok(Stmt::Try {
            resources,
            body,
            catches,
            finally,
        })
    }

    fn parse_decl(&mut self, semi: bool, type_params: Vec<TypeParamDecl>) -> Result<Stmt, String> {
        // 局部变量允许带修饰符：`final int a = 1;`
        self.skip_annotations();
        self.skip_modifiers();
        // 类型名（可能是泛型 / 数组）
        let ty = self.parse_type()?;
        let name = self.expect_ident()?;
        let name_dims = self.skip_brackets() / 2;
        self.pos += name_dims * 2;

        // 方法定义（有返回类型）
        if self.check(P::LParen) {
            return self.parse_func_after_name(name, true, type_params, Some(ty));
        }

        let mut items = Vec::new();
        let init = if self.eat(P::Assign) {
            Some(self.parse_assignment()?)
        } else {
            None
        };
        let mut first_ty = ty.clone();
        first_ty.dims += name_dims;
        items.push(DeclItem {
            ty: first_ty,
            name,
            init,
        });
        while self.eat(P::Comma) {
            let n = self.expect_ident()?;
            let dims = self.skip_brackets() / 2;
            self.pos += dims * 2;
            let init = if self.eat(P::Assign) {
                Some(self.parse_assignment()?)
            } else {
                None
            };
            let mut item_ty = ty.clone();
            item_ty.dims += dims;
            items.push(DeclItem {
                ty: item_ty,
                name: n,
                init,
            });
        }
        if semi {
            self.expect(P::Semi)?;
        }
        Ok(Stmt::Decl(items))
    }

    fn parse_func(&mut self, type_params: Vec<TypeParamDecl>) -> Result<Stmt, String> {
        let name = self.expect_ident()?;
        self.parse_func_after_name(name, false, type_params, None)
    }

    fn parse_func_after_name(
        &mut self,
        name: String,
        typed: bool,
        type_params: Vec<TypeParamDecl>,
        ret: Option<TypeRef>,
    ) -> Result<Stmt, String> {
        self.expect(P::LParen)?;
        let mut params = Vec::new();
        let mut varargs = false;
        let mut varargs_at: Option<usize> = None;
        if !self.check(P::RParen) {
            loop {
                // 省略返回类型的方法里形参也可以带类型：`add(int a, int b) {}`。
                let typed_param = typed
                    || matches!(self.scan_type_from(self.pos), Some(e) if matches!(self.tok_at(e), Tok::Ident(_)));
                if typed_param {
                    self.skip_annotations();
                    self.skip_modifiers();
                    let mut ty = self.parse_type()?;
                    if self.eat(P::Ellipsis) {
                        varargs = true;
                        varargs_at = Some(params.len());
                    }
                    let n = self.expect_ident()?;
                    let dims = self.skip_brackets() / 2;
                    self.pos += dims * 2;
                    ty.dims += dims;
                    params.push(Param { name: n.into(), ty: Rc::new(ty) });
                } else {
                    let n = self.expect_ident()?;
                    params.push(Param {
                        name: n.into(),
                        ty: Rc::new(TypeRef::new("Object")),
                    });
                }
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        if varargs_at.is_some_and(|i| i + 1 != params.len()) {
            return Err(format!(
                "Parse error at line {}: varargs parameter must be the last parameter",
                self.line()
            ));
        }
        self.expect(P::RParen)?;
        if self.eat_ident("throws") {
            loop {
                let _ = self.parse_type_name()?;
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        let body = self.parse_block_stmts()?;
        Ok(Stmt::Func(Rc::new(FuncDef {
            name,
            type_params,
            params,
            varargs,
            ret,
            body,
        })))
    }

    fn parse_block_stmts(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(P::LBrace)?;
        let mut stmts = Vec::new();
        let mut lines = Vec::new();
        while !self.check(P::RBrace) && !self.at_end() {
            lines.push(self.tokens[self.pos].line);
            stmts.push(self.parse_statement()?);
        }
        self.expect(P::RBrace)?;
        // 记下每条语句的起始行，按语句列表的缓冲区地址关联（见 `block_lines`）。
        // 空列表的 `as_ptr()` 是悬垂地址，所有空块共用一个键，不登记。
        if !stmts.is_empty() {
            self.block_lines.insert(stmts.as_ptr() as usize, lines);
        }
        Ok(stmts)
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.enter_limit(MAX_EXPR_DEPTH)?;
        let r = self.parse_assignment();
        self.leave();
        r
    }

    fn parse_assignment(&mut self) -> Result<Expr, String> {
        // 右结合的 `a = b = c = ...` 每层都递归，同样计入深度预算。
        self.enter_limit(MAX_EXPR_DEPTH)?;
        let r = self.parse_assignment_inner();
        self.leave();
        r
    }

    fn parse_assignment_inner(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_ternary()?;
        let op = match self.peek() {
            Tok::P(P::Assign) => Some(None),
            Tok::P(P::PlusAssign) => Some(Some(BinOp::Add)),
            Tok::P(P::MinusAssign) => Some(Some(BinOp::Sub)),
            Tok::P(P::StarAssign) => Some(Some(BinOp::Mul)),
            Tok::P(P::SlashAssign) => Some(Some(BinOp::Div)),
            Tok::P(P::PercentAssign) => Some(Some(BinOp::Mod)),
            Tok::P(P::AmpAssign) => Some(Some(BinOp::BitAnd)),
            Tok::P(P::PipeAssign) => Some(Some(BinOp::BitOr)),
            Tok::P(P::CaretAssign) => Some(Some(BinOp::BitXor)),
            Tok::P(P::ShlAssign) => Some(Some(BinOp::Shl)),
            Tok::P(P::ShrAssign) => Some(Some(BinOp::Shr)),
            Tok::P(P::ShrUAssign) => Some(Some(BinOp::ShrU)),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            let rhs = self.parse_assignment()?;
            return Ok(match op {
                None => Expr::Assign(Box::new(lhs), Box::new(rhs)),
                Some(op) => Expr::OpAssign(op, Box::new(lhs), Box::new(rhs)),
            });
        }
        Ok(lhs)
    }

    fn parse_ternary(&mut self) -> Result<Expr, String> {
        self.enter_limit(MAX_EXPR_DEPTH)?;
        let r = self.parse_ternary_inner();
        self.leave();
        r
    }

    fn parse_ternary_inner(&mut self) -> Result<Expr, String> {
        let cond = self.parse_binary(0)?;
        if self.eat(P::Question) {
            let a = self.parse_ternary()?;
            self.expect(P::Colon)?;
            let b = self.parse_ternary()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(a), Box::new(b)));
        }
        Ok(cond)
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            if self.is_ident("instanceof") && 7 >= min_prec {
                self.pos += 1;
                let type_name = self.parse_type_name()?;
                // Java 21 记录模式：`x instanceof Point(int a, int b)`
                if self.check(P::LParen) {
                    if !looks_like_type(&type_name) {
                        return Err(self.err("record pattern must start with a capitalized type name"));
                    }
                    let components = self.parse_record_pattern_components()?;
                    lhs = Expr::InstanceOfPattern(
                        Box::new(lhs),
                        Pattern::Record {
                            type_name,
                            components,
                        },
                    );
                    continue;
                }
                // Java 16 模式匹配：`x instanceof Foo f`
                let binding = if let Tok::Ident(n) = self.peek().clone() {
                    self.pos += 1;
                    Some(n)
                } else {
                    None
                };
                lhs = Expr::InstanceOf(Box::new(lhs), type_name, binding);
                continue;
            }
            let (op, prec) = match self.peek() {
                Tok::P(P::OrOr) => (BinOp::Or, 1),
                Tok::P(P::AndAnd) => (BinOp::And, 2),
                Tok::P(P::Pipe) => (BinOp::BitOr, 3),
                Tok::P(P::Caret) => (BinOp::BitXor, 4),
                Tok::P(P::Amp) => (BinOp::BitAnd, 5),
                Tok::P(P::EqEq) => (BinOp::Eq, 6),
                Tok::P(P::NotEq) => (BinOp::Ne, 6),
                Tok::P(P::Lt) => (BinOp::Lt, 7),
                Tok::P(P::Gt) => (BinOp::Gt, 7),
                Tok::P(P::LtEq) => (BinOp::Le, 7),
                Tok::P(P::GtEq) => (BinOp::Ge, 7),
                Tok::P(P::Shl) => (BinOp::Shl, 8),
                Tok::P(P::Shr) => (BinOp::Shr, 8),
                Tok::P(P::ShrU) => (BinOp::ShrU, 8),
                Tok::P(P::Plus) => (BinOp::Add, 9),
                Tok::P(P::Minus) => (BinOp::Sub, 9),
                Tok::P(P::Star) => (BinOp::Mul, 10),
                Tok::P(P::Slash) => (BinOp::Div, 10),
                Tok::P(P::Percent) => (BinOp::Mod, 10),
                _ => break,
            };
            if prec < min_prec {
                break;
            }
            self.pos += 1;
            let rhs = self.parse_binary(prec + 1)?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        // `!!!!!…x`、`- - - -x` 这类一元运算符链不经 parse_expr，这里单独计入深度预算。
        self.enter_limit(MAX_EXPR_DEPTH)?;
        let r = self.parse_unary_inner();
        self.leave();
        r
    }

    fn parse_unary_inner(&mut self) -> Result<Expr, String> {
        if self.check(P::LParen) {
            if let Some(cast) = self.try_parse_cast()? {
                return Ok(cast);
            }
        }
        if self.eat(P::Not) {
            return Ok(Expr::Unary(UnOp::Not, Box::new(self.parse_unary()?)));
        }
        if self.eat(P::Tilde) {
            return Ok(Expr::Unary(UnOp::BitNot, Box::new(self.parse_unary()?)));
        }
        // `-2147483648`：Java 允许 int 最小值这样写（字面量本身超出上限，
        // 但作为一元负号的直接操作数合法），不能按超范围字面量报错。
        if self.check(P::Minus)
            && matches!(self.peek_at(1), Tok::Int(v) if *v == i32::MAX as i64 + 1)
        {
            self.pos += 2;
            return Ok(Expr::Int(i32::MIN as i64));
        }
        // `-9223372036854775808L` 同理：lexer 把这个超上限的字面量发成 `LongMinPending`，
        // 只有这里（一元负号之后）把它折叠成 `Long::MIN`，别的位置一律报错。
        if self.check(P::Minus) && matches!(self.peek_at(1), Tok::LongMinPending) {
            self.pos += 2;
            return Ok(Expr::Long(i64::MIN));
        }
        if self.eat(P::Minus) {
            return Ok(Expr::Unary(UnOp::Neg, Box::new(self.parse_unary()?)));
        }
        if self.eat(P::Plus) {
            return Ok(Expr::Unary(UnOp::Plus, Box::new(self.parse_unary()?)));
        }
        if self.eat(P::Inc) {
            let target = self.parse_unary()?;
            return Ok(Expr::IncDec {
                target: Box::new(target),
                delta: 1,
                prefix: true,
            });
        }
        if self.eat(P::Dec) {
            let target = self.parse_unary()?;
            return Ok(Expr::IncDec {
                target: Box::new(target),
                delta: -1,
                prefix: true,
            });
        }
        self.parse_postfix()
    }

    /// `(X) …` 里的 X 是否按类型名处理（`next` 是右括号之后的那个 token）。
    ///
    /// 首字母大写或基本类型照旧；脚本里声明过的类型不论大小写都算，
    /// 所以小写类名的 `(foo) x` 也能识别成强转。
    fn is_cast_name(&self, head: &str, next: &Tok) -> bool {
        if looks_like_type(head) {
            // `(X) - 1`：X 是大写变量时这是减法。Java 靠符号表区分，这里没有，
            // 只在「不是基本类型、脚本里也没声明这个类、后面紧跟 `+`/`-`」时按二元运算处理；
            // `(Foo) -x` 对引用类型本身不合法，误判面很小。
            if matches!(next, Tok::P(P::Plus | P::Minus)) {
                return is_primitive(head) || self.is_known_class(head);
            }
            return true;
        }
        self.is_known_class(head)
    }

    fn is_known_class(&self, head: &str) -> bool {
        let last = head.rsplit('.').next().unwrap_or(head);
        self.class_names.contains(last)
    }

    /// 尝试把 `(Type) expr` 解析为强制转换；不满足条件时回退。
    fn try_parse_cast(&mut self) -> Result<Option<Expr>, String> {
        let save = self.pos;
        let start = save + 1; // 跳过 (
        // 先用只读扫描确认「(类型) 表达式」的形状，再交给 parse_type 破坏性解析。
        // parse_type 会把 `<<` / `>>` 原地改写成 `<` / `>`（见 eat_type_open），
        // 推测解析失败回滚位置也还原不了 token，`(x << 2)` 会被误读成 `(x < 2)`。
        let end = match self.scan_type_from(start) {
            Some(e) => e,
            None => return Ok(None),
        };
        let mut head = String::new();
        let mut k = start;
        loop {
            match self.tok_at(k) {
                Tok::Ident(s) => {
                    head.push_str(s);
                    k += 1;
                }
                _ => break,
            }
            if matches!(self.tok_at(k), Tok::P(P::Dot)) && matches!(self.tok_at(k + 1), Tok::Ident(_))
            {
                head.push('.');
                k += 1;
            } else {
                break;
            }
        }
        if !self.is_cast_name(&head, self.tok_at(end + 1))
            || !matches!(self.tok_at(end), Tok::P(P::RParen))
            || !can_start_expr(self.tok_at(end + 1))
        {
            return Ok(None);
        }
        self.pos = start;
        let ty = self.parse_type()?;
        self.pos += 1; // 跳过右括号
        let inner = self.parse_unary()?;
        Ok(Some(Expr::Cast(ty, Box::new(inner))))
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_primary()?;
        loop {
            if self.eat(P::Dot) {
                // 显式方法类型实参：`<T>foo(...)`
                if matches!(self.peek(), Tok::P(P::Lt) | Tok::P(P::Shl)) {
                    let mut type_args = Vec::new();
                    self.eat_type_open();
                    if !self.eat_type_close() {
                        loop {
                            type_args.push(self.parse_type()?);
                            if self.eat(P::Comma) {
                                continue;
                            }
                            break;
                        }
                        if !self.eat_type_close() {
                            return Err(self.err("unclosed generic argument list"));
                        }
                    }
                    let name = self.expect_ident()?;
                    self.expect(P::LParen)?;
                    let args = self.parse_args()?;
                    e = Expr::TypedCall {
                        callee: Box::new(Expr::Member(Box::new(e), name)),
                        type_args,
                        args,
                    };
                    continue;
                }
                if self.eat_ident("class") {
                    let name = expr_type_name(&e)
                        .ok_or_else(|| self.err("cannot resolve the type name before .class"))?;
                    e = Expr::ClassLit(name);
                } else if self.is_ident("new") {
                    // 成员内部类实例化：`outer.new Inner(args)`
                    self.pos += 1;
                    let name = self.expect_ident()?;
                    self.expect(P::LParen)?;
                    let args = self.parse_args()?;
                    e = Expr::NewInner {
                        outer: Box::new(e),
                        name,
                        args,
                    };
                } else {
                    let name = self.expect_ident()?;
                    e = Expr::Member(Box::new(e), name);
                }
            } else if self.eat(P::ColonColon) {
                let name = self.expect_ident()?;
                e = Expr::MethodRef(Box::new(e), name);
            } else if self.eat(P::LParen) {
                let args = self.parse_args()?;
                e = Expr::Call(Box::new(e), args);
            } else if self.check(P::LBracket) && matches!(self.peek_at(1), Tok::P(P::RBracket)) {
                // 数组类型的 Class 字面量：`char[].class`、`int[][].class`。
                let base = match expr_type_name(&e) {
                    Some(n) if looks_like_type(&n) => n,
                    _ => return Err(self.err("`[]` may only follow a type name (e.g. char[].class)")),
                };
                let mut dims = 0usize;
                while self.check(P::LBracket) && matches!(self.peek_at(1), Tok::P(P::RBracket)) {
                    self.pos += 2;
                    dims += 1;
                }
                if !(self.eat(P::Dot) && self.eat_ident("class")) {
                    return Err(self.err("array types may only be used in .class literals"));
                }
                e = Expr::ClassLit(format!("{base}{}", "[]".repeat(dims)));
            } else if self.eat(P::LBracket) {
                let idx = self.parse_expr()?;
                self.expect(P::RBracket)?;
                e = Expr::Index(Box::new(e), Box::new(idx));
            } else if self.eat(P::Inc) {
                e = Expr::IncDec {
                    target: Box::new(e),
                    delta: 1,
                    prefix: false,
                };
            } else if self.eat(P::Dec) {
                e = Expr::IncDec {
                    target: Box::new(e),
                    delta: -1,
                    prefix: false,
                };
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn parse_args(&mut self) -> Result<Vec<Expr>, String> {
        let mut args = Vec::new();
        if self.eat(P::RParen) {
            return Ok(args);
        }
        loop {
            args.push(self.parse_expr()?);
            if self.eat(P::Comma) {
                continue;
            }
            break;
        }
        self.expect(P::RParen)?;
        Ok(args)
    }

    fn parse_array_literal(&mut self) -> Result<Expr, String> {
        self.expect(P::LBrace)?;
        let mut items = Vec::new();
        while !self.check(P::RBrace) && !self.at_end() {
            items.push(self.parse_expr()?);
            if !self.eat(P::Comma) {
                break;
            }
        }
        self.expect(P::RBrace)?;
        Ok(Expr::ArrayLit(items))
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.peek().clone() {
            Tok::Int(v) => {
                // 只有 `-2147483648` 这个特例可以带 2147483648，其余超上限都按 Java 报错。
                if v > i32::MAX as i64 {
                    return Err(self.err("integer number too large"));
                }
                self.pos += 1;
                Ok(Expr::Int(v))
            }
            Tok::Long(v) => {
                self.pos += 1;
                Ok(Expr::Long(v))
            }
            Tok::LongMinPending => Err(self.err("integer number too large")),
            Tok::Float(v) => {
                self.pos += 1;
                Ok(Expr::Float(v))
            }
            Tok::Float32(v) => {
                self.pos += 1;
                Ok(Expr::Float32(v))
            }
            Tok::Str(s) => {
                self.pos += 1;
                Ok(Expr::Str(s))
            }
            Tok::Char(c) => {
                self.pos += 1;
                Ok(Expr::Char(c))
            }
            Tok::Ident(name) => {
                // switch 表达式（Java 14）
                if name == "switch" && matches!(self.peek_at(1), Tok::P(P::LParen)) {
                    let (subject, sections) = self.parse_switch_core()?;
                    return Ok(Expr::Switch {
                        subject: Box::new(subject),
                        sections,
                    });
                }
                // 单参数 lambda：x -> ...
                if matches!(self.peek_at(1), Tok::P(P::Arrow)) {
                    self.pos += 2;
                    let body = self.parse_lambda_body()?;
                    return Ok(Expr::Lambda {
                        params: vec![Param {
                            name: name.into(),
                            ty: Rc::new(TypeRef::new("Object")),
                        }],
                        body,
                    });
                }
                self.pos += 1;
                match name.as_str() {
                    "true" => Ok(Expr::Bool(true)),
                    "false" => Ok(Expr::Bool(false)),
                    "null" => Ok(Expr::Null),
                    "this" => Ok(Expr::This),
                    "super" => Ok(Expr::Super),
                    "new" => {
                        let base = self.parse_type_without_dims()?;
                        if self.check(P::LBracket) {
                            let mut dims = Vec::new();
                            while self.eat(P::LBracket) {
                                if self.eat(P::RBracket) {
                                    dims.push(None);
                                } else {
                                    let e = self.parse_expr()?;
                                    self.expect(P::RBracket)?;
                                    dims.push(Some(e));
                                }
                            }
                            let init = if self.check(P::LBrace) {
                                Some(Box::new(self.parse_array_literal()?))
                            } else {
                                None
                            };
                            Ok(Expr::NewArray {
                                elem_type: base,
                                dims,
                                init,
                            })
                        } else {
                            // Java 的类实例创建语法必须带参数列表：`new Foo` 是编译错误，
                            // 只有 `new Foo()`（可带匿名类体）或数组创建才是合法写法。
                            self.expect(P::LParen)?;
                            let args = self.parse_args()?;
                            // 匿名内部类：new Foo() { ... }
                            if self.check(P::LBrace) {
                                let def = self.parse_anon_class(&base)?;
                                return Ok(Expr::NewAnon {
                                    base,
                                    args,
                                    def: Box::new(def),
                                });
                            }
                            Ok(Expr::New(base, args))
                        }
                    }
                    _ => Ok(Expr::Var(name)),
                }
            }
            Tok::P(P::LParen) => {
                if let Some(lambda) = self.try_parse_lambda()? {
                    return Ok(lambda);
                }
                self.pos += 1;
                let e = self.parse_expr()?;
                self.expect(P::RParen)?;
                Ok(e)
            }
            Tok::P(P::LBrace) => self.parse_array_literal(),
            other => Err(self.err(format!("unexpected token: {:?}", other))),
        }
    }

    fn parse_lambda_body(&mut self) -> Result<Rc<LambdaBody>, String> {
        if self.check(P::LBrace) {
            Ok(Rc::new(LambdaBody::Block(self.parse_block_stmts()?)))
        } else {
            Ok(Rc::new(LambdaBody::Expr(Box::new(self.parse_assignment()?))))
        }
    }

    /// 若当前位置是 `(params) ->` 则按 lambda 解析。
    /// 从 `start`（指向 `(`）向后找与之配对的 `)`，返回配对括号在 token 流中的下标。
    ///
    /// 以前每个调用点都从自己开始逐个数括号，表达式里括号嵌套多时是 O(n²)；
    /// 现在把配对下标配一次，全部调用点共用。返回 None 表示 token 流耗尽或超过 4096。
    fn matching_paren(&mut self, start: usize) -> Option<usize> {
        if let Some(&m) = self.paren_pairs.get(&start) {
            return m;
        }
        // 迭代扫描，用显式栈记录未闭合的 `(`，不递归：脚本里括号嵌套很深时
        // 递归会打爆工作线程的栈。途中配对成功的内层括号一并记下。
        let mut stack: Vec<usize> = vec![start];
        let mut result = None;
        let mut k = start + 1;
        while k <= start + 4096 {
            match self.tok_at(k) {
                Tok::P(P::LParen) => stack.push(k),
                Tok::P(P::RParen) => {
                    if let Some(open) = stack.pop() {
                        self.paren_pairs.insert(open, Some(k));
                    }
                    if stack.is_empty() {
                        result = Some(k);
                        break;
                    }
                }
                Tok::Eof => break,
                _ => {}
            }
            k += 1;
        }
        // 只给 `start` 本身记否定结果：内层括号在这里超出 4096 窗口不代表它自己不配对。
        if result.is_none() {
            self.paren_pairs.insert(start, None);
        }
        result
    }

    fn try_parse_lambda(&mut self) -> Result<Option<Expr>, String> {
        let save = self.pos;
        let k = match self.matching_paren(save) {
            Some(end) => end - save,
            None => return Ok(None),
        };
        if !matches!(self.peek_at(k + 1), Tok::P(P::Arrow)) {
            return Ok(None);
        }
        self.pos += 1; // (
        let mut params = Vec::new();
        if !self.check(P::RParen) {
            loop {
                self.skip_annotations();
                self.skip_modifiers();
                // 声明了类型就保留下来（bsh 用形参类型做签名校验和强类型绑定）。
                let mut ty = TypeRef::new("Object");
                if let Some(t) = self.scan_type_from(self.pos) {
                    if matches!(self.tok_at(t), Tok::Ident(_)) {
                        ty = self.parse_type()?;
                    }
                }
                let n = self.expect_ident()?;
                // C 风格数组：`int a[]`
                let brackets = self.skip_brackets();
                self.pos += brackets;
                if brackets > 0 {
                    ty.dims += brackets / 2;
                }
                params.push(Param { name: n.into(), ty: Rc::new(ty) });
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        self.expect(P::RParen)?;
        self.expect(P::Arrow)?;
        let body = self.parse_lambda_body()?;
        Ok(Some(Expr::Lambda { params, body }))
    }

    /// 解析匿名内部类的类体，父类型由运行期按 `base` 判定并补上。
    fn parse_anon_class(&mut self, base: &TypeRef) -> Result<ClassDef, String> {
        let simple = simple_type_name(&base.raw);
        // 用 checked_add 而不是 fetch_add：序号溢出后回绕会重新产出 `Simple$0`，
        // 覆盖会话里已有的同名类，旧实例会解析到错误的方法。
        let ordinal = ANON_COUNTER
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| self.err("anonymous class counter overflowed"))?;
        let name = format!("{simple}${ordinal}");
        let mut def = ClassDef {
            name: name.clone(),
            kind: ClassKind::Class,
            type_params: Vec::new(),
            super_name: None,
            interfaces: Vec::new(),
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
        };
        self.expect(P::LBrace)?;
        self.parse_class_body(&mut def, &name, ClassKind::Class)?;
        Ok(def)
    }
}

fn expr_type_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Var(n) => Some(n.clone()),
        Expr::Member(b, n) => {
            let base = expr_type_name(b)?;
            Some(format!("{base}.{n}"))
        }
        _ => None,
    }
}

impl Parser {
    fn parse_modifiers(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            if self.is_ident("non")
                && matches!(self.peek_at(1), Tok::P(P::Minus))
                && matches!(self.peek_at(2), Tok::Ident(n) if n == "sealed")
            {
                self.pos += 3;
                out.push("non-sealed".to_string());
                continue;
            }
            let m = match self.peek() {
                Tok::Ident(n) if MODIFIERS.contains(&n.as_str()) => n.clone(),
                _ => break,
            };
            // `sealed` 是上下文关键字：后面不是类型声明时它是普通名字（`sealed = 1;`）。
            if m == "sealed" && !self.sealed_starts_type_decl() {
                break;
            }
            self.pos += 1;
            out.push(m);
        }
        out
    }

    /// `sealed` 之后（跳过其余修饰符）是否是 class / interface / enum / record / 注解。
    fn sealed_starts_type_decl(&self) -> bool {
        let mut k = self.pos + 1;
        loop {
            if matches!(self.tok_at(k), Tok::Ident(n) if n == "non")
                && matches!(self.tok_at(k + 1), Tok::P(P::Minus))
            {
                k += 3;
            } else if matches!(self.tok_at(k), Tok::Ident(n) if MODIFIERS.contains(&n.as_str())) {
                k += 1;
            } else {
                break;
            }
        }
        matches!(self.tok_at(k), Tok::P(P::At))
            || matches!(self.tok_at(k), Tok::Ident(n) if matches!(n.as_str(), "class" | "interface" | "enum" | "record"))
    }

    fn next_is_assign(&self) -> bool {
        matches!(
            self.peek_at(1),
            Tok::P(
                P::Assign | P::PlusAssign | P::MinusAssign | P::StarAssign | P::SlashAssign
                    | P::PercentAssign | P::AmpAssign | P::PipeAssign | P::CaretAssign
                    | P::ShlAssign | P::ShrAssign | P::ShrUAssign
            )
        )
    }

    fn parse_method_rest(
        &mut self,
        name: String,
        type_params: Vec<TypeParamDecl>,
        ret: Option<TypeRef>,
    ) -> Result<MethodDef, String> {
        self.expect(P::LParen)?;
        let mut params = Vec::new();
        let mut varargs = false;
        let mut varargs_at: Option<usize> = None;
        if !self.check(P::RParen) {
            loop {
                self.skip_annotations();
                self.skip_modifiers();
                let mut ty = self.parse_type()?;
                if self.eat(P::Ellipsis) {
                    varargs = true;
                    varargs_at = Some(params.len());
                }
                let n = self.expect_ident()?;
                let dims = self.skip_brackets() / 2;
                self.pos += dims * 2;
                ty.dims += dims;
                params.push(Param { name: n.into(), ty: Rc::new(ty) });
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        if varargs_at.is_some_and(|i| i + 1 != params.len()) {
            return Err(format!(
                "Parse error at line {}: varargs parameter must be the last parameter",
                self.line()
            ));
        }
        self.expect(P::RParen)?;
        if self.eat_ident("throws") {
            loop {
                let _ = self.parse_type_name()?;
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        let (body, is_abstract) = if self.eat(P::Semi) {
            (Vec::new(), true)
        } else if self.check(P::LBrace) {
            (self.parse_block_stmts()?, false)
        } else {
            return Err(self.err("method is missing a body"));
        };
        Ok(MethodDef {
            name,
            type_params,
            params,
            varargs,
            ret,
            is_static: false,
            is_abstract,
            body,
            annotations: Vec::new(),
        })
    }

    fn parse_class(
        &mut self,
        kind: ClassKind,
        mods: &[String],
        annotations: Vec<Annotation>,
    ) -> Result<Stmt, String> {
        self.pos += 1; // class / interface / enum
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        let mut super_name: Option<String> = None;
        let mut super_type: Option<TypeRef> = None;
        let mut interfaces: Vec<String> = Vec::new();
        let mut interface_types: Vec<TypeRef> = Vec::new();
        if self.eat_ident("extends") {
            loop {
                let t = self.parse_type()?;
                if kind == ClassKind::Class && super_type.is_none() {
                    super_name = Some(t.raw.clone());
                    super_type = Some(t);
                } else {
                    interfaces.push(t.raw.clone());
                    interface_types.push(t);
                }
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        if self.eat_ident("implements") {
            loop {
                let t = self.parse_type()?;
                interfaces.push(t.raw.clone());
                interface_types.push(t);
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        let mut permits: Vec<String> = Vec::new();
        if self.eat_ident("permits") {
            loop {
                permits.push(self.parse_type_name()?);
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        self.expect(P::LBrace)?;

        let mut def = ClassDef {
            name: name.clone(),
            kind,
            type_params,
            super_name,
            interfaces,
            super_type,
            interface_types,
            fields: Vec::new(),
            methods: Vec::new(),
            ctors: Vec::new(),
            enum_consts: Vec::new(),
            static_init: Vec::new(),
            instance_init: Vec::new(),
            is_record: false,
            components: Vec::new(),
            component_types: Vec::new(),
            is_sealed: mods.iter().any(|m| m == "sealed"),
            permits,
            is_non_sealed: mods.iter().any(|m| m == "non-sealed"),
            is_final: mods.iter().any(|m| m == "final"),
            // 接口/枚举本身隐式 static；只有 class 才可能是非静态内部类。
            is_static: mods.iter().any(|m| m == "static") || kind != ClassKind::Class,
            nested: Vec::new(),
            annotations,
        };
        self.parse_class_body(&mut def, &name, kind)?;
        Ok(Stmt::Class(def))
    }

    /// 解析类体 `{ ... }`，record 复用同一套成员解析。
    fn parse_class_body(
        &mut self,
        def: &mut ClassDef,
        name: &str,
        kind: ClassKind,
    ) -> Result<(), String> {
        self.enter()?;
        // 嵌套类会复用这个临时累加器，先存外层的，解析完再恢复。
        let saved = std::mem::take(&mut self.static_lines_tmp);
        let r = self.parse_class_body_inner(def, name, kind);
        let lines = std::mem::replace(&mut self.static_lines_tmp, saved);
        if r.is_ok() {
            self.block_lines
                .insert(def.static_init.as_ptr() as usize, lines);
        }
        self.leave();
        r
    }

    fn parse_class_body_inner(
        &mut self,
        def: &mut ClassDef,
        name: &str,
        kind: ClassKind,
    ) -> Result<(), String> {
        if kind == ClassKind::Enum {
            loop {
                if self.check(P::RBrace) || self.check(P::Semi) {
                    break;
                }
                self.skip_annotations();
                let cname = self.expect_ident()?;
                let mut args = Vec::new();
                if self.eat(P::LParen) {
                    args = self.parse_args()?;
                }
                // `RED { ... }`：常量匿名类体，作为枚举的嵌套类型注册为 `Enum$1`。
                let mut body_class = None;
                if self.check(P::LBrace) {
                    self.expect(P::LBrace)?;
                    let simple = (def
                        .enum_consts
                        .iter()
                        .filter(|c| c.body_class.is_some())
                        .count()
                        + 1)
                    .to_string();
                    let mut anon = ClassDef {
                        name: simple.clone(),
                        kind: ClassKind::Class,
                        type_params: Vec::new(),
                        super_name: Some(name.to_string()),
                        interfaces: Vec::new(),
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
                    };
                    self.parse_class_body(&mut anon, "", ClassKind::Class)?;
                    def.nested.push(anon);
                    body_class = Some(simple);
                }
                def.enum_consts.push(EnumConst {
                    name: cname,
                    args,
                    body_class,
                });
                if !self.eat(P::Comma) {
                    break;
                }
            }
            self.eat(P::Semi);
        }

        while !self.check(P::RBrace) && !self.at_end() {
            if self.eat(P::Semi) {
                continue;
            }
            let annots = self.parse_annotations()?;
            let mods = self.parse_modifiers();
            let annots = {
                let mut a = annots;
                a.extend(self.parse_annotations()?);
                a
            };
            // 接口成员默认 static 只适用于字段；接口方法是实例方法（Java 语义）。
            // 注解类型的元素方法同样是实例方法。
            let explicit_static = mods.iter().any(|m| m == "static");
            let is_static = explicit_static || kind == ClassKind::Interface;

            // 接口与注解类型不允许初始化块（JLS 9.3），`static { }` 与裸 `{ }` 都非法。
            // 若不先拦截，接口里的 `{ }` 会因为「接口成员默认 static」被当成 static 初始化块吸收。
            if self.check(P::LBrace)
                && matches!(kind, ClassKind::Interface | ClassKind::Annotation)
            {
                let what = if kind == ClassKind::Interface {
                    "interface"
                } else {
                    "annotation type"
                };
                return Err(self.err(format!("initializer block not allowed in {what}")));
            }

            // static { ... }
            if is_static && self.check(P::LBrace) {
                let stmts = self.parse_block_stmts()?;
                // static_init 是把多个 static 块拼接起来的，地址和单独解析出来的列表不同；
                // 这里先收集行号，等类体解析完再按拼接后的地址登记。
                let lines = self
                    .block_lines
                    .get(&(stmts.as_ptr() as usize))
                    .cloned()
                    .unwrap_or_default();
                self.static_lines_tmp.extend(lines);
                def.static_init.extend(stmts);
                continue;
            }

            // { ... }：实例初始化块（static 块已在上面处理）
            if self.check(P::LBrace) {
                let stmts = self.parse_block_stmts()?;
                let after = def.fields.iter().filter(|f| !f.is_static).count();
                def.instance_init.push(InitBlock {
                    after_fields: after,
                    body: stmts,
                });
                continue;
            }

            // 嵌套类型：收集到外层类，运行期按 Outer$Inner 注册
            if self.is_ident("class")
                || self.is_ident("interface")
                || self.is_ident("enum")
                || self.is_ident("record")
            {
                let inner = if self.is_ident("interface") {
                    ClassKind::Interface
                } else if self.is_ident("enum") {
                    ClassKind::Enum
                } else {
                    ClassKind::Class
                };
                let stmt = if self.is_ident("record") {
                    self.parse_record(&mods, annots)?
                } else {
                    self.parse_class(inner, &mods, annots)?
                };
                if let Stmt::Class(inner_def) = stmt {
                    def.nested.push(inner_def);
                }
                continue;
            }

            // record 紧凑构造器：`Point { ... }`
            if def.is_record
                && self.is_ident(name)
                && matches!(self.peek_at(1), Tok::P(P::LBrace))
            {
                self.pos += 1;
                let mut body = self.parse_block_stmts()?;
                // 紧凑构造器末尾自动把（可能被重新赋值的）参数写入字段
                for p in &def.components {
                    body.push(Stmt::Expr(Expr::Assign(
                        Box::new(Expr::Member(Box::new(Expr::This), p.clone())),
                        Box::new(Expr::Var(p.clone())),
                    )));
                }
                let ctor_params: Vec<Param> = def
                    .components
                    .iter()
                    .zip(def.component_types.iter())
                    .map(|(n, t)| Param {
                        name: n.as_str().into(),
                        ty: Rc::new(t.clone()),
                    })
                    .collect();
                def.ctors.push(Rc::new(MethodDef {
                    name: name.to_string(),
                    type_params: Vec::new(),
                    params: ctor_params,
                    varargs: false,
                    ret: None,
                    is_static: false,
                    is_abstract: false,
                    body,
                    annotations: Vec::new(),
                }));
                continue;
            }

            // 构造器
            if self.is_ident(name) && matches!(self.peek_at(1), Tok::P(P::LParen)) {
                self.pos += 1;
                let mut m = self.parse_method_rest(name.to_string(), Vec::new(), None)?;
                m.is_static = false;
                m.annotations = annots;
                def.ctors.push(Rc::new(m));
                continue;
            }

            // 泛型方法：`<T extends X> ...`
            let mut type_params = Vec::new();
            if self.check(P::Lt) {
                type_params = self.parse_type_params()?;
            }

            // 带返回类型的方法，或字段
            let save = self.pos;
            let edits = self.type_edits.len();
            if let Ok(ty) = self.parse_type() {
                if matches!(self.peek(), Tok::Ident(_)) {
                    let member_name = self.expect_ident()?;
                    if self.check(P::LParen) {
                        let mut m = self.parse_method_rest(
                            member_name,
                            type_params,
                            Some(ty),
                        )?;
                        m.is_static = explicit_static;
                        m.annotations = annots.clone();
                        def.methods.push(Rc::new(m));
                        continue;
                    }
                    // 字段（支持 `int a, b;` 与 `int a[];`）
                    let mut fname = member_name;
                    loop {
                        let mut fty = ty.clone();
                        let brackets = self.skip_brackets();
                        self.pos += brackets;
                        fty.dims += brackets / 2;
                        let init = if self.eat(P::Assign) {
                            Some(self.parse_assignment()?)
                        } else {
                            None
                        };
                        def.fields.push(FieldDef {
                            name: fname,
                            ty: fty,
                            is_static,
                            init,
                            annotations: annots.clone(),
                        });
                        if !self.eat(P::Comma) {
                            break;
                        }
                        fname = self.expect_ident()?;
                    }
                    self.expect(P::Semi)?;
                    continue;
                }
            }
            self.backtrack(save, edits);

            // 无返回类型的方法
            if matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::P(P::LParen))
            {
                let mname = self.expect_ident()?;
                let mut m = self.parse_method_rest(mname, type_params, None)?;
                m.is_static = explicit_static;
                m.annotations = annots.clone();
                def.methods.push(Rc::new(m));
                continue;
            }

            return Err(self.err("cannot parse class member"));
        }
        self.expect(P::RBrace)?;
        Ok(())
    }

    /// 解析 `record Name(T a, T b) ...`，展开为字段、全参构造器与访问器。
    fn parse_record(&mut self, mods: &[String], annotations: Vec<Annotation>) -> Result<Stmt, String> {
        if mods.iter().any(|m| m == "sealed" || m == "non-sealed") {
            return Err(self.err("record cannot be declared sealed or non-sealed"));
        }
        self.pos += 1; // record
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(P::LParen)?;
        let mut params: Vec<String> = Vec::new();
        let mut param_types: Vec<TypeRef> = Vec::new();
        if !self.check(P::RParen) {
            loop {
                let mut ty = self.parse_type()?;
                let pname = self.expect_ident()?;
                let dims = self.skip_brackets() / 2;
                self.pos += dims * 2;
                ty.dims += dims;
                params.push(pname);
                param_types.push(ty);
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        self.expect(P::RParen)?;

        let mut interfaces: Vec<String> = Vec::new();
        let mut interface_types: Vec<TypeRef> = Vec::new();
        if self.eat_ident("implements") {
            loop {
                let t = self.parse_type()?;
                interfaces.push(t.raw.clone());
                interface_types.push(t);
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }
        if self.eat_ident("permits") {
            loop {
                let _ = self.parse_type_name()?;
                if !self.eat(P::Comma) {
                    break;
                }
            }
        }

        let mut def = ClassDef {
            name: name.clone(),
            kind: ClassKind::Class,
            type_params,
            super_name: None,
            interfaces,
            super_type: None,
            interface_types,
            fields: params
                .iter()
                .zip(param_types.iter())
                .map(|(p, t)| FieldDef {
                    name: p.clone(),
                    ty: t.clone(),
                    is_static: false,
                    init: None,
                    annotations: Vec::new(),
                })
                .collect(),
            methods: Vec::new(),
            ctors: Vec::new(),
            enum_consts: Vec::new(),
            static_init: Vec::new(),
            instance_init: Vec::new(),
            is_record: true,
            components: params.clone(),
            component_types: param_types.clone(),
            is_sealed: false,
            permits: Vec::new(),
            is_non_sealed: false,
            // record 隐式 final
            is_final: true,
            // 嵌套 record 隐式 static，拿不到外部类的类型参数
            is_static: true,
            nested: Vec::new(),
            annotations,
        };

        if self.check(P::LBrace) {
            self.expect(P::LBrace)?;
            self.parse_class_body(&mut def, &name, ClassKind::Class)?;
        }

        // 访问器：a()（用户显式定义时不覆盖）
        for (p, t) in params.iter().zip(param_types.iter()) {
            if !def
                .methods
                .iter()
                .any(|m| m.name == *p && m.params.is_empty())
            {
                def.methods.push(Rc::new(MethodDef {
                    name: p.clone(),
                    type_params: Vec::new(),
                    params: Vec::new(),
                    varargs: false,
                    ret: Some(t.clone()),
                    is_static: false,
                    is_abstract: false,
                    body: vec![Stmt::Return(Some(Expr::Var(p.clone())))],
                    annotations: Vec::new(),
                }));
            }
        }

        // 没有显式规范构造器或紧凑构造器时，补一个默认全参构造器
        let same_params = def
            .ctors
            .iter()
            .any(|c| c.params.len() == params.len() && c.params.iter().zip(params.iter()).all(|(a, b)| &*a.name == b.as_str()));
        if !same_params {
            let ctor_body: Vec<Stmt> = params
                .iter()
                .map(|p| {
                    Stmt::Expr(Expr::Assign(
                        Box::new(Expr::Member(Box::new(Expr::This), p.clone())),
                        Box::new(Expr::Var(p.clone())),
                    ))
                })
                .collect();
            let ctor_params: Vec<Param> = params
                .iter()
                .zip(param_types.iter())
                .map(|(n, t)| Param {
                    name: n.as_str().into(),
                    ty: Rc::new(t.clone()),
                })
                .collect();
            def.ctors.push(Rc::new(MethodDef {
                name: name.clone(),
                type_params: Vec::new(),
                params: ctor_params,
                varargs: false,
                ret: None,
                is_static: false,
                is_abstract: false,
                body: ctor_body,
                annotations: Vec::new(),
            }));
        }
        Ok(Stmt::Class(def))
    }
}

#[cfg(test)]
mod annotation_tests {
    use super::parse;
    use crate::ast::{ClassKind, Stmt};

    fn class<'a>(stmts: &'a [Stmt], i: usize) -> &'a crate::ast::ClassDef {
        match &stmts[i] {
            Stmt::Class(d) => d,
            other => panic!("expected class, got {other:?}"),
        }
    }

    #[test]
    fn parses_annotation_declaration_and_usages() {
        let src = "@interface test { String value(); }\n\
                   class A { @test(\"xxx\") public static void m() {} }";
        let stmts = parse(src).expect("annotation syntax should parse");

        let ann = class(&stmts, 0);
        assert_eq!(ann.kind, ClassKind::Annotation);
        assert_eq!(ann.name, "test");
        assert_eq!(ann.methods.len(), 1);

        let a = class(&stmts, 1);
        assert_eq!(a.methods[0].annotations.len(), 1);
        assert_eq!(a.methods[0].annotations[0].name, "test");
        assert_eq!(a.methods[0].annotations[0].args.len(), 1);
        assert!(a.methods[0].annotations[0].args[0].0.is_none());
    }

    #[test]
    fn keeps_named_annotation_arguments() {
        let src = "@interface M { int a(); String b(); }\n\
                   @M(a = 1, b = \"x\") class A {}";
        let stmts = parse(src).expect("named arguments should parse");
        let a = class(&stmts, 1);
        assert_eq!(a.annotations.len(), 1);
        let args = &a.annotations[0].args;
        assert_eq!(args.len(), 2);
        assert_eq!(args[0].0.as_deref(), Some("a"));
        assert_eq!(args[1].0.as_deref(), Some("b"));
    }

    #[test]
    fn rejects_initializer_blocks_in_interface() {
        // 裸 `{ }` 不能被当成接口成员的 static 初始化块吸收。
        let err = parse("interface I { { int x = 1; } }").unwrap_err();
        assert!(
            err.contains("initializer block not allowed in interface"),
            "{err}"
        );
        // `static { }` 在接口里同样非法。
        let err = parse("interface I { static { } }").unwrap_err();
        assert!(
            err.contains("initializer block not allowed in interface"),
            "{err}"
        );
        // 注解类型同样不允许初始化块。
        let err = parse("@interface A { { } }").unwrap_err();
        assert!(
            err.contains("initializer block not allowed in annotation type"),
            "{err}"
        );
    }

    #[test]
    fn validates_sealed_types_nested_in_classes() {
    #[test]
    fn contextual_keywords_and_untyped_methods() {
        // 省略返回类型的方法：形参可以带类型，也可以带类型形参。
        assert!(parse("add(int a, int b) { return a + b; }").is_ok());
        assert!(parse("<T> add(T a) { return a; }").is_ok());
        assert!(parse("add(a, b) { return a; }").is_ok());
        // `sealed` 后面不是类型声明时是普通名字。
        assert!(parse("sealed = 1; print(sealed);").is_ok());
        assert!(parse("sealed class Shape {}").is_ok());
        assert!(parse("sealed public class Shape {}").is_ok());
        // `yield(1);` 是方法调用；switch 里的 yield 语句不受影响。
        for src in ["yield(1);", "yield = 2;"] {
            let Ok(stmts) = parse(src) else { panic!("{src}") };
            assert!(matches!(stmts[0], Stmt::Expr(_)), "{src}");
        }
        assert!(parse("int yield = 1;").is_ok());
        assert!(parse("int s = switch (1) { case 1: yield 10; default: yield 20; };").is_ok());
        // 十六进制浮点不支持，但要报出明确的错误。
        for src in ["int x = 0x1p3;", "double d = 0x1.8p1;"] {
            let err = parse(src).unwrap_err();
            assert!(err.contains("hexadecimal floating-point literals are not supported"), "{err}");
        }
        assert!(parse("int y = 0xFF;").is_ok());
    }
        // 嵌套 sealed 的直接子类型必须 final / sealed / non-sealed。
        let err = parse(
            "class Outer { sealed interface Shape permits Circle {} \
             static class Circle implements Shape {} }",
        )
        .unwrap_err();
        assert!(
            err.contains("must be declared final, sealed or non-sealed"),
            "{err}"
        );
        // 嵌套 non-sealed 必须存在 sealed 父类型。
        let err = parse("class Outer { non-sealed class Foo {} }").unwrap_err();
        assert!(err.contains("has no sealed supertype"), "{err}");

        // 合法的嵌套 sealed 声明继续通过。
        assert!(parse(
            "class Outer { sealed interface Shape permits Circle {} \
             static final class Circle implements Shape {} }",
        )
        .is_ok());
    }
}
