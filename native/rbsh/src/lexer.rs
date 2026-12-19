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
    /// 这个 token 前面是否有空白或注释（区分 `yield(1)` 与 `yield (1)`）。
    pub ws_before: bool,
}

fn starts_with_chars(chars: &[char], i: usize, pat: &[char]) -> bool {
    chars.get(i..i + pat.len()).map_or(false, |w| w == pat)
}

fn push_tok(
    out: &mut Vec<Token>,
    cols: &mut Vec<usize>,
    ws_before: &mut bool,
    start: usize,
    line_starts: &[usize],
    tok: Token,
) {
    let tok = Token {
        ws_before: *ws_before,
        ..tok
    };
    *ws_before = false;
    // start 所在行的行首下标：line_starts 单调递增，取不超过 start 的最后一个。
    let ls = line_starts.partition_point(|&s| s <= start) - 1;
    cols.push(start - line_starts[ls] + 1);
    out.push(tok);
}

/// 分词，同时返回每个 token 首字符的列号（从 1 开始，按 Unicode 字符计），与 token 一一对应。
pub fn tokenize_with_cols(src: &str) -> Result<(Vec<Token>, Vec<usize>), String> {
    let chars: Vec<char> = src.chars().collect();
    let mut line_starts: Vec<usize> = vec![0];
    for (k, c) in chars.iter().enumerate() {
        if *c == '\n' {
            line_starts.push(k + 1);
        }
    }
    let mut cols = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut out = Vec::new();
    // 当前位置前面是否隔了空白或注释
    let mut ws_before = false;
    // 当前 token 首字符的下标，用来算列号。
    let mut tok_start = 0usize;

    while i < chars.len() {
        tok_start = i;
        let c = chars[i];
        if c == '\n' {
            line += 1;
            i += 1;
            ws_before = true;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            ws_before = true;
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
                ws_before = true;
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
                        ws_before = true;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(format!("Parse error at line {line}: Unclosed block comment"));
                }
                ws_before = true;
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
            push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
                ws_before: false,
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
                // Java 的字符串字面量不能跨行。漏写右引号时若继续往下扫，会吞到
                // 下一行（甚至很远处）的引号，报错位置离真正的错误很远，所以直接报未闭合。
                if ch == '\n' || ch == '\r' {
                    return Err(format!(
                        "Parse error at line {start_line}: unclosed string literal"
                    ));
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
                        '0'..='7' => {
                            let (v, last) = read_octal_escape(&chars, i, line)?;
                            s.push(v as char);
                            i = last;
                        }
                        '\\' => s.push('\\'),
                        '"' => s.push('"'),
                        '\'' => s.push('\''),
                        's' => s.push(' '),
                        'u' => {
                            let (unit, last) = read_unicode_escape(&chars, i, line)?;
                            i = push_code_unit(&mut s, &chars, unit, last);
                        }
                        // Java 对未知转义直接报编译错误，不能原样保留（否则 `"\101"` 这类
                        // 拼写错误会静默变成别的内容）。
                        _ => {
                            return Err(format!(
                                "Parse error at line {line}: Illegal escape character: \\{e}"
                            ))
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
            push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
                ws_before: false,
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
                    '0'..='7' => {
                        let (v, last) = read_octal_escape(&chars, i, line)?;
                        i = last;
                        v as u32
                    }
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
                    other => {
                        return Err(format!(
                            "Parse error at line {line}: Illegal escape character: \\{other}"
                        ))
                    }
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
            push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
                ws_before: false,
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
                // 十六进制浮点（`0x1p3`、`0x1.8p1`）不支持：单独报错，否则会被拆成
                // 整数 `0x1` 加上标识符 `p3` / 小数 `.8p1`，报出不相干的错误。
                if i < chars.len() && matches!(chars[i], '.' | 'p' | 'P') {
                    return Err(format!(
                        "Parse error at line {start_line}: hexadecimal floating-point literals are not supported"
                    ));
                }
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
                    // 超过 32 位在 Java 里同样是编译错误（`0x1FFFFFFFF` too large）。
                    if v > u32::MAX as u64 {
                        return Err(format!(
                            "Parse error at line {line}: integer number too large"
                        ));
                    }
                    Tok::Int((v as u32) as i32 as i64)
                };
                push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
                    ws_before: false,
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
                } else if v > u32::MAX as u64 {
                    return Err(format!(
                        "Parse error at line {line}: integer number too large"
                    ));
                } else {
                    Tok::Int((v as u32) as i32 as i64)
                };
                push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
                    ws_before: false,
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
            // 数字分隔符 `_` 不参与解析；没有分隔符时直接借用原串，不再分配。
            let cleaned_owned: String;
            let cleaned: &str = if text_wo_suffix.contains('_') {
                cleaned_owned = text_wo_suffix.chars().filter(|c| *c != '_').collect();
                &cleaned_owned
            } else {
                text_wo_suffix
            };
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
            // `-9223372036854775808L` 是「一元负号 + 9223372036854775808L」的合法特例，
            // 字面量本身超出 long 上限：按 u64 解析，前一个 token 是 `-` 时用 i64::MIN 标记
            // 交给 parser 折叠，否则按 Java 报错。十六进制 / 二进制字面量不受此限。
            let parse_long = |s: &str, octal: bool| -> Result<i64, String> {
                if !octal {
                    if let Ok(v) = s.parse::<u64>() {
                        if v <= i64::MAX as u64 {
                            return Ok(v as i64);
                        }
                        if v == i64::MIN as u64
                            && matches!(out.last().map(|t| &t.tok), Some(Tok::P(P::Minus)))
                        {
                            return Ok(i64::MIN);
                        }
                    }
                    return Err(format!("Parse error at line {line}: integer number too large"));
                }
                parse_int(s)
            };
            let tok = match suffix {
                Some('l') => Tok::Long(parse_long(cleaned, is_octal)?),
                // `f`/`F` 后缀是 float，`d`/`D` 后缀是 double（Java 语义）。
                Some('f') => Tok::Float32(check_f32(
                    cleaned
                        .parse::<f32>()
                        .map_err(|_| format!("Parse error at line {line}: Illegal floating-point number {text}"))?,
                    &text,
                    line,
                )?),
                Some('d') => Tok::Float(check_f64(
                    cleaned
                        .parse::<f64>()
                        .map_err(|_| format!("Parse error at line {line}: Illegal floating-point number {text}"))?,
                    &text,
                    line,
                )?),
                _ => {
                    if is_float {
                        Tok::Float(check_f64(
                            cleaned
                                .parse::<f64>()
                                .map_err(|_| format!("Parse error at line {line}: Illegal floating-point number {text}"))?,
                            &text,
                            line,
                        )?)
                    } else {
                        let v = parse_int(cleaned)?;
                        // 三种进制对无后缀 int 字面量的上限规则与 Java 对齐：
                        // 十进制上限是 2147483647（`-2147483648` 是「一元负号 + 2147483648」
                        // 的合法特例，交给 parser 判定）；八进制上限是 037777777777，
                        // 按位取 32 位补码（`037777777777` 是 int 的 -1）。
                        if is_octal {
                            if v as u64 > u32::MAX as u64 {
                                return Err(format!(
                                    "Parse error at line {line}: integer number too large"
                                ));
                            }
                            Tok::Int((v as u32) as i32 as i64)
                        } else {
                            if v > i32::MAX as i64 + 1 {
                                return Err(format!(
                                    "Parse error at line {line}: integer number too large"
                                ));
                            }
                            Tok::Int(v)
                        }
                    }
                }
            };
            push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
                ws_before: false,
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
            push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
                ws_before: false,
                tok: Tok::Ident(name),
                line,
            });
            continue;
        }
        // 运算符 / 标点。直接比较字符切片，不为每个符号临时拼 String。
        if starts_with_chars(&chars, i, &['>', '>', '>', '=']) {
            push_tok(
                &mut out,
                &mut cols,
                &mut ws_before,
                tok_start,
                &line_starts,
                Token {
                    ws_before: false,
                    tok: Tok::P(P::ShrUAssign),
                    line,
                },
            );
            i += 4;
            continue;
        }
        let c1 = chars.get(i + 1).copied();
        let c2 = chars.get(i + 2).copied();
        let punct3 = match (c, c1, c2) {
            ('>', Some('>'), Some('>')) => Some((P::ShrU, 3)),
            ('<', Some('<'), Some('=')) => Some((P::ShlAssign, 3)),
            ('>', Some('>'), Some('=')) => Some((P::ShrAssign, 3)),
            ('.', Some('.'), Some('.')) => Some((P::Ellipsis, 3)),
            _ => None,
        };
        if let Some((p, n)) = punct3 {
            push_tok(
                &mut out,
                &mut cols,
                &mut ws_before,
                tok_start,
                &line_starts,
                Token {
                    ws_before: false,
                    tok: Tok::P(p),
                    line,
                },
            );
            i += n;
            continue;
        }
        let punct = match (c, c1) {
            ('+', Some('+')) => Some((P::Inc, 2)),
            ('-', Some('-')) => Some((P::Dec, 2)),
            ('+', Some('=')) => Some((P::PlusAssign, 2)),
            ('-', Some('=')) => Some((P::MinusAssign, 2)),
            ('*', Some('=')) => Some((P::StarAssign, 2)),
            ('/', Some('=')) => Some((P::SlashAssign, 2)),
            ('%', Some('=')) => Some((P::PercentAssign, 2)),
            ('&', Some('=')) => Some((P::AmpAssign, 2)),
            ('|', Some('=')) => Some((P::PipeAssign, 2)),
            ('^', Some('=')) => Some((P::CaretAssign, 2)),
            ('=', Some('=')) => Some((P::EqEq, 2)),
            ('!', Some('=')) => Some((P::NotEq, 2)),
            ('<', Some('=')) => Some((P::LtEq, 2)),
            ('>', Some('=')) => Some((P::GtEq, 2)),
            ('&', Some('&')) => Some((P::AndAnd, 2)),
            ('|', Some('|')) => Some((P::OrOr, 2)),
            ('<', Some('<')) => Some((P::Shl, 2)),
            ('>', Some('>')) => Some((P::Shr, 2)),
            ('-', Some('>')) => Some((P::Arrow, 2)),
            (':', Some(':')) => Some((P::ColonColon, 2)),
            _ => None,
        };
        if let Some((p, n)) = punct {
            push_tok(
                &mut out,
                &mut cols,
                &mut ws_before,
                tok_start,
                &line_starts,
                Token {
                    ws_before: false,
                    tok: Tok::P(p),
                    line,
                },
            );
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
        push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
            ws_before: false,
            tok: Tok::P(p),
            line,
        });
        i += 1;
    }

    push_tok(&mut out, &mut cols, &mut ws_before, tok_start, &line_starts, Token {
        ws_before: false,
        tok: Tok::Eof,
        line,
    });
    Ok((out, cols))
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
            '0'..='7' => {
                let (v, last) = read_octal_escape(&chars, i, 0)?;
                out.push(v as char);
                i = last + 1;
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
                let (unit, last) = read_unicode_escape(&chars, i, 0)?;
                i = push_code_unit(&mut out, &chars, unit, last) + 1;
            }
            other => {
                return Err(format!("Illegal escape character in text block: \\{other}"))
            }
        }
    }
    Ok(out)
}

/// 读取八进制转义（`\0`–`\377`），`i` 指向第一位数字，返回字节值和最后一位数字的位置。
/// 与 Java 一致：最多 3 位；首位是 4–7 时超过 `\377`，最多 2 位。
fn read_octal_escape(chars: &[char], i: usize, line: usize) -> Result<(u8, usize), String> {
    let digit = |k: usize| chars.get(k).and_then(|c| c.to_digit(8));
    let first = digit(i)
        .ok_or_else(|| format!("Parse error at line {line}: Illegal escape character"))?;
    let max_len = if first < 4 { 3 } else { 2 };
    let mut v = first;
    let mut used = 1;
    while used < max_len {
        match digit(i + used) {
            Some(d) => {
                v = v * 8 + d;
                used += 1;
            }
            None => break,
        }
    }
    Ok((v as u8, i + used - 1))
}

/// 读取 `\uXXXX`，`i` 指向字母 `u`。返回码元和最后一个十六进制位的位置。
fn read_unicode_escape(chars: &[char], mut i: usize, line: usize) -> Result<(u16, usize), String> {
    let mut hex = String::new();
    for _ in 0..4 {
        i += 1;
        match chars.get(i) {
            Some(c) if c.is_ascii_hexdigit() => hex.push(*c),
            _ => return Err(format!("Parse error at line {line}: Illegal unicode escape")),
        }
    }
    Ok((u16::from_str_radix(&hex, 16).unwrap_or(0), i))
}

/// 把一个 UTF-16 码元写入字符串，`i` 指向该码元最后一个十六进制位。
/// Java 字符串按 UTF-16 存，`\uD83D\uDE00` 是一对代理项；Rust 的 String 只能存完整字符，
/// 所以高位代理后紧跟 `\u` 形式的低位代理时合并成一个字符。孤立代理项无法表示，
/// 按 Java 编码器的做法替换成 U+FFFD。返回消费后的位置。
fn push_code_unit(out: &mut String, chars: &[char], unit: u16, i: usize) -> usize {
    if (0xD800..0xDC00).contains(&unit) {
        if chars.get(i + 1) == Some(&'\\') && chars.get(i + 2) == Some(&'u') {
            if let Ok((low, last)) = read_unicode_escape(chars, i + 2, 0) {
                if (0xDC00..0xE000).contains(&low) {
                    let cp = 0x10000 + (((unit - 0xD800) as u32) << 10) + (low - 0xDC00) as u32;
                    if let Some(c) = char::from_u32(cp) {
                        out.push(c);
                        return last;
                    }
                }
            }
        }
        out.push('\u{FFFD}');
        return i;
    }
    match char::from_u32(unit as u32) {
        Some(c) => out.push(c),
        None => out.push('\u{FFFD}'),
    }
    i
}

/// Java 语义：非零浮点字面量溢出成无穷大是编译错误，而不是静默得到 `inf`。
fn check_f64(v: f64, text: &str, line: usize) -> Result<f64, String> {
    if v.is_infinite() {
        Err(format!(
            "Parse error at line {line}: floating-point number too large: {text}"
        ))
    } else {
        Ok(v)
    }
}

fn check_f32(v: f32, text: &str, line: usize) -> Result<f32, String> {
    if v.is_infinite() {
        Err(format!(
            "Parse error at line {line}: floating-point number too large: {text}"
        ))
    } else {
        Ok(v)
    }
}
