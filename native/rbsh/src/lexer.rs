//! 词法分析：BeanShell 子集的 token 化。

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Ident(String),
    Int(i64),
    /// 带 `L` 后缀的整数字面量（long）。
    Long(i64),
    /// 浮点字面量，按 Java 的 double 精度保存。
    Float(f64),
    /// 带 `f`/`F` 后缀的浮点字面量（float）。
    Float32(f32),
    Str(String),
    /// 字符字面量，按 Java 的 16 位语义保存（可能是孤立代理项）。
    Char(u16),
    P(P),
    Eof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum P {
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Dot,
    Assign,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    PercentAssign,
    EqEq,
    NotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    Not,
    AndAnd,
    OrOr,
    Amp,
    Pipe,
    Caret,
    Tilde,
    Shl,
    Shr,
    ShrU,
    AmpAssign,
    PipeAssign,
    CaretAssign,
    ShlAssign,
    ShrAssign,
    ShrUAssign,
    Inc,
    Dec,
    Question,
    Colon,
    At,
    Ellipsis,
    Arrow,
    ColonColon,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub tok: Tok,
    pub line: usize,
}

pub fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut out = Vec::new();

    while i < chars.len() {
        let c = chars[i];
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // 注释
        if c == '/' && i + 1 < chars.len() {
            let n = chars[i + 1];
            if n == '/' {
                i += 2;
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if n == '*' {
                i += 2;
                let mut closed = false;
                while i + 1 < chars.len() {
                    if chars[i] == '\n' {
                        line += 1;
                    }
                    if chars[i] == '*' && chars[i + 1] == '/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(format!("Parse error at line {line}: Unclosed block comment"));
                }
                continue;
            }
        }
        // 文本块 """..."""
        if c == '"' && i + 2 < chars.len() && chars[i + 1] == '"' && chars[i + 2] == '"' {
            let start_line = line;
            i += 3;
            // 开分隔符后允许紧跟一个换行，不计入内容
            if i < chars.len() && chars[i] == '\r' {
                i += 1;
                if i < chars.len() && chars[i] == '\n' {
                    i += 1;
                }
                line += 1;
            } else if i < chars.len() && chars[i] == '\n' {
                i += 1;
                line += 1;
            }
            let mut raw = String::new();
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '"'
                    && i + 2 < chars.len()
                    && chars[i + 1] == '"'
                    && chars[i + 2] == '"'
                {
                    i += 3;
                    closed = true;
                    break;
                }
                if chars[i] == '\\' {
                    raw.push('\\');
                    i += 1;
                    if i < chars.len() {
                        if chars[i] == '\n' {
                            line += 1;
                        }
                        raw.push(chars[i]);
                        i += 1;
                    }
                    continue;
                }
                if chars[i] == '\n' {
                    line += 1;
                }
                raw.push(chars[i]);
                i += 1;
            }
            if !closed {
                return Err(format!("Parse error at line {start_line}: Unclosed text block"));
            }
            let text = strip_text_block(&raw);
            let text = unescape_text_block(&text)?;
            out.push(Token {
                tok: Tok::Str(text),
                line: start_line,
            });
            continue;
        }
        // 字符串
        if c == '"' {
            let start_line = line;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '"' {
                    i += 1;
                    closed = true;
                    break;
                }
                if ch == '\n' {
                    line += 1;
                }
                if ch == '\\' {
                    i += 1;
                    if i >= chars.len() {
                        break;
                    }
                    let e = chars[i];
                    match e {
                        'n' => s.push('\n'),
                        't' => s.push('\t'),
                        'r' => s.push('\r'),
                        'b' => s.push('\u{8}'),
                        'f' => s.push('\u{c}'),
                        '0' => s.push('\0'),
                        '\\' => s.push('\\'),
                        '"' => s.push('"'),
                        '\'' => s.push('\''),
                        's' => s.push(' '),
                        'u' => {
                            let mut hex = String::new();
                            for _ in 0..4 {
                                i += 1;
                                if i < chars.len() {
                                    hex.push(chars[i]);
                                }
                            }
                            match u32::from_str_radix(&hex, 16)
                                .ok()
                                .and_then(char::from_u32)
                            {
                                Some(uc) => s.push(uc),
                                None => return Err(format!("Parse error at line {line}: Illegal unicode escape")),
                            }
                        }
                        _ => {
                            s.push('\\');
                            s.push(e);
                        }
                    }
                    i += 1;
                    continue;
                }
                s.push(ch);
                i += 1;
            }
            if !closed {
                return Err(format!("Parse error at line {start_line}: Unclosed string literal"));
            }
            out.push(Token {
                tok: Tok::Str(s),
                line: start_line,
            });
            continue;
        }
        // 字符字面量
        if c == '\'' {
            let start_line = line;
            i += 1;
            if i >= chars.len() {
                return Err(format!("Parse error at line {line}: Unclosed character literal"));
            }
            // Java 的 char 是 16 位，允许孤立代理项（`'\uD800'`）；Rust 的 char 不行，
            // 所以字面量直接按 u16 保存，超出 BMP 才报错。
            let mut code = chars[i] as u32;
            if chars[i] == '\\' {
                i += 1;
                if i >= chars.len() {
                    return Err(format!("Parse error at line {line}: Unclosed character literal"));
                }
                code = match chars[i] {
                    'n' => 10,
                    't' => 9,
                    'r' => 13,
                    'b' => 8,
                    'f' => 12,
                    '0' => 0,
                    '\\' => 92,
                    '\'' => 39,
                    '"' => 34,
                    'u' => {
                        let mut hex = String::new();
                        for _ in 0..4 {
                            i += 1;
                            if i < chars.len() {
                                hex.push(chars[i]);
                            } else {
                                return Err(format!("Parse error at line {line}: Illegal unicode escape"));
                            }
                        }
                        match u16::from_str_radix(&hex, 16) {
                            Ok(v) => v as u32,
                            Err(_) => {
                                return Err(format!("Parse error at line {line}: Illegal unicode escape"))
                            }
                        }
                    }
                    other => other as u32,
                };
            }
            i += 1;
            if i >= chars.len() || chars[i] != '\'' {
                return Err(format!("Parse error at line {line}: Unclosed character literal"));
            }
            i += 1;
            let ch = match u16::try_from(code) {
                Ok(v) => v,
                Err(_) => {
                    return Err(format!("Parse error at line {line}: character literal out of range"))
                }
            };
            out.push(Token {
                tok: Tok::Char(ch),
                line: start_line,
            });
            continue;
        }
        // 数字
        if c.is_ascii_digit() || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) {
            let start = i;
            let start_line = line;
            let mut is_float = c == '.';
            if c == '0' && i + 1 < chars.len() && (chars[i + 1] == 'x' || chars[i + 1] == 'X') {
                i += 2;
                let hs = i;
                while i < chars.len() && (chars[i].is_ascii_hexdigit() || chars[i] == '_') {
                    i += 1;
                }
                let text: String = chars[hs..i].iter().filter(|ch| **ch != '_').collect();
                // 十六进制字面量可带 `L` 后缀；`0xFFFFFFFFFFFFFFFFL` 是 -1L。
                let mut is_long = false;
                if i < chars.len() && matches!(chars[i], 'l' | 'L') {
                    is_long = true;
                    i += 1;
                }
                let v = u64::from_str_radix(&text, 16)
                    .map_err(|_| format!("Parse error at line {line}: Illegal hexadecimal number"))?;
                let tok = if is_long {
                    Tok::Long(v as i64)
                } else {
                    // 无后缀时按 32 位补码解释：`0xFFFFFFFF` 是 int 的 -1。
                    Tok::Int(if v <= u32::MAX as u64 {
                        (v as u32) as i32 as i64
                    } else {
                        v as i64
                    })
                };
                out.push(Token {
                    tok,
                    line: start_line,
                });
                continue;
            }
            if c == '0' && i + 1 < chars.len() && (chars[i + 1] == 'b' || chars[i + 1] == 'B') {
                i += 2;
                let bs = i;
                while i < chars.len() && (chars[i] == '0' || chars[i] == '1' || chars[i] == '_') {
                    i += 1;
                }
                let text: String = chars[bs..i].iter().filter(|ch| **ch != '_').collect();
                let mut is_long = false;
                if i < chars.len() && matches!(chars[i], 'l' | 'L') {
                    is_long = true;
                    i += 1;
                }
                let v = u64::from_str_radix(&text, 2)
                    .map_err(|_| format!("Parse error at line {line}: Illegal binary number"))?;
                let tok = if is_long {
                    Tok::Long(v as i64)
                } else {
                    Tok::Int(if v <= u32::MAX as u64 {
                        (v as u32) as i32 as i64
                    } else {
                        v as i64
                    })
                };
                out.push(Token {
                    tok,
                    line: start_line,
                });
                continue;
            }
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                i += 1;
            }
            if i < chars.len() && chars[i] == '.' && !is_float {
                // 避免把 1..2 之类（不存在）误判；简易处理
                is_float = true;
                i += 1;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
            }
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                is_float = true;
                i += 1;
                if i < chars.len() && (chars[i] == '+' || chars[i] == '-') {
                    i += 1;
                }
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '_') {
                    i += 1;
                }
            }
            // 类型后缀
            let mut suffix = None;
            if i < chars.len() && matches!(chars[i], 'l' | 'L' | 'f' | 'F' | 'd' | 'D') {
                suffix = Some(chars[i].to_ascii_lowercase());
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            let text_wo_suffix = match suffix {
                Some(_) => &text[..text.len() - 1],
                None => &text[..],
            };
            // 数字分隔符 `_` 不参与解析
            let cleaned: String = text_wo_suffix.chars().filter(|c| *c != '_').collect();
            let cleaned = cleaned.as_str();
            // java 八进制：以 0 开头、长度大于 1 的纯数字整数
            let is_octal =
                !is_float && cleaned.len() > 1 && cleaned.starts_with('0');
            let parse_int = |s: &str| -> Result<i64, String> {
                if is_octal {
                    if s.chars().any(|c| !c.is_ascii_digit() || c == '8' || c == '9') {
                        return Err(format!("Parse error at line {line}: Illegal octal number {text}"));
                    }
                    i64::from_str_radix(s, 8)
                        .map_err(|_| format!("Parse error at line {line}: Illegal integer {text}"))
                } else {
                    s.parse::<i64>()
                        .map_err(|_| format!("Parse error at line {line}: Illegal integer {text}"))
                }
            };
            let tok = match suffix {
                Some('l') => Tok::Long(parse_int(cleaned)?),
                // `f`/`F` 后缀是 float，`d`/`D` 后缀是 double（Java 语义）。
                Some('f') => Tok::Float32(
                    cleaned
                        .parse::<f32>()
                        .map_err(|_| format!("Parse error at line {line}: Illegal floating-point number {text}"))?,
                ),
                Some('d') => Tok::Float(
                    cleaned
                        .parse::<f64>()
                        .map_err(|_| format!("Parse error at line {line}: Illegal floating-point number {text}"))?,
                ),
                _ => {
                    if is_float {
                        Tok::Float(
                            cleaned
                                .parse::<f64>()
                                .map_err(|_| format!("Parse error at line {line}: Illegal floating-point number {text}"))?,
                        )
                    } else {
                        let v = parse_int(cleaned)?;
                        // Java：十进制 int 字面量上限是 2147483647；
                        // `-2147483648` 是「一元负号 + 2147483648」的合法特例，交给 parser 判定。
                        if !is_octal && v > i32::MAX as i64 + 1 {
                            return Err(format!(
                                "Parse error at line {line}: integer number too large"
                            ));
                        }
                        Tok::Int(v)
                    }
                }
            };
            out.push(Token {
                tok,
                line: start_line,
            });
            continue;
        }
        // 标识符
        if c == '_' || c == '$' || c.is_alphabetic() {
            let start = i;
            while i < chars.len()
                && (chars[i] == '_' || chars[i] == '$' || chars[i].is_alphanumeric())
            {
                i += 1;
            }
            let name: String = chars[start..i].iter().collect();
            out.push(Token {
                tok: Tok::Ident(name),
                line,
            });
            continue;
        }
        // 运算符 / 标点
        let four: String = chars[i..(i + 4).min(chars.len())].iter().collect();
        match four.as_str() {
            ">>>=" => {
                out.push(Token {
                    tok: Tok::P(P::ShrUAssign),
                    line,
                });
                i += 4;
                continue;
            }
            _ => {}
        }
        let three: String = chars[i..(i + 3).min(chars.len())].iter().collect();
        let punct3 = match three.as_str() {
            ">>>" => Some((P::ShrU, 3)),
            "<<=" => Some((P::ShlAssign, 3)),
            ">>=" => Some((P::ShrAssign, 3)),
            "..." => Some((P::Ellipsis, 3)),
            _ => None,
        };
        if let Some((p, n)) = punct3 {
            out.push(Token {
                tok: Tok::P(p),
                line,
            });
            i += n;
            continue;
        }
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        let punct = match two.as_str() {
            "++" => Some((P::Inc, 2)),
            "--" => Some((P::Dec, 2)),
            "+=" => Some((P::PlusAssign, 2)),
            "-=" => Some((P::MinusAssign, 2)),
            "*=" => Some((P::StarAssign, 2)),
            "/=" => Some((P::SlashAssign, 2)),
            "%=" => Some((P::PercentAssign, 2)),
            "&=" => Some((P::AmpAssign, 2)),
            "|=" => Some((P::PipeAssign, 2)),
            "^=" => Some((P::CaretAssign, 2)),
            "==" => Some((P::EqEq, 2)),
            "!=" => Some((P::NotEq, 2)),
            "<=" => Some((P::LtEq, 2)),
            ">=" => Some((P::GtEq, 2)),
            "&&" => Some((P::AndAnd, 2)),
            "||" => Some((P::OrOr, 2)),
            "<<" => Some((P::Shl, 2)),
            ">>" => Some((P::Shr, 2)),
            "->" => Some((P::Arrow, 2)),
            "::" => Some((P::ColonColon, 2)),
            _ => None,
        };
        if let Some((p, n)) = punct {
            out.push(Token {
                tok: Tok::P(p),
                line,
            });
            i += n;
            continue;
        }
        let p = match c {
            '(' => P::LParen,
            ')' => P::RParen,
            '{' => P::LBrace,
            '}' => P::RBrace,
            '[' => P::LBracket,
            ']' => P::RBracket,
            ',' => P::Comma,
            ';' => P::Semi,
            '.' => P::Dot,
            '=' => P::Assign,
            '+' => P::Plus,
            '-' => P::Minus,
            '*' => P::Star,
            '/' => P::Slash,
            '%' => P::Percent,
            '<' => P::Lt,
            '>' => P::Gt,
            '!' => P::Not,
            '&' => P::Amp,
            '|' => P::Pipe,
            '^' => P::Caret,
            '~' => P::Tilde,
            '?' => P::Question,
            ':' => P::Colon,
            '@' => P::At,
            _ => return Err(format!("Parse error at line {line}: Illegal character '{c}'")),
        };
        out.push(Token {
            tok: Tok::P(p),
            line,
        });
        i += 1;
    }

    out.push(Token {
        tok: Tok::Eof,
        line,
    });
    Ok(out)
}

/// 去掉文本块的公共缩进与行尾空白（Java 文本块规则）。
fn strip_text_block(raw: &str) -> String {
    let mut lines: Vec<&str> = raw.split('\n').collect();
    // 闭分隔符所在行通常只有缩进空白，直接丢弃
    if let Some(last) = lines.last() {
        if last.trim().is_empty() {
            lines.pop();
        }
    }
    let mut min_indent: Option<usize> = None;
    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();
        min_indent = Some(min_indent.map_or(indent, |m| m.min(indent)));
    }
    let n = min_indent.unwrap_or(0);
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        let stripped = if line.len() >= n && line.is_char_boundary(n) {
            &line[n..]
        } else {
            line.trim_start()
        };
        out.push(stripped.trim_end().to_string());
    }
    out.join("\n")
}

/// 处理文本块中的转义（含 `\s` 与反斜杠行连接）。
fn unescape_text_block(raw: &str) -> Result<String, String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c != '\\' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            out.push('\\');
            break;
        }
        let e = chars[i];
        match e {
            'n' => {
                out.push('\n');
                i += 1;
            }
            't' => {
                out.push('\t');
                i += 1;
            }
            'r' => {
                out.push('\r');
                i += 1;
            }
            'b' => {
                out.push('\u{8}');
                i += 1;
            }
            'f' => {
                out.push('\u{c}');
                i += 1;
            }
            '0' => {
                out.push('\0');
                i += 1;
            }
            's' => {
                out.push(' ');
                i += 1;
            }
            '\\' => {
                out.push('\\');
                i += 1;
            }
            '"' => {
                out.push('"');
                i += 1;
            }
            '\'' => {
                out.push('\'');
                i += 1;
            }
            '\n' => {
                // 行连接：换行本身不产生字符
                i += 1;
            }
            '\r' => {
                i += 1;
                if i < chars.len() && chars[i] == '\n' {
                    i += 1;
                }
            }
            'u' => {
                let mut hex = String::new();
                for _ in 0..4 {
                    i += 1;
                    if i < chars.len() {
                        hex.push(chars[i]);
                    }
                }
                i += 1;
                match u32::from_str_radix(&hex, 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    Some(uc) => out.push(uc),
                    None => return Err("Illegal unicode escape in text block".to_string()),
                }
            }
            other => {
                out.push('\\');
                out.push(other);
                i += 1;
            }
        }
    }
    Ok(out)
}
