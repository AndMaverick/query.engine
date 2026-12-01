//! SQL lexer. Produces tokens with 1-based line/column positions.

use crate::error::{Error, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    /// Bare word (keyword or identifier); stored upper-cased alongside the original.
    Word(String, String),
    /// "quoted identifier"
    Quoted(String),
    Str(String),
    Int(i64),
    Float(f64),
    /// `?` (None) or `$n` (Some(n))
    Param(Option<usize>),
    Sym(&'static str),
    Eof,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub line: usize,
    pub col: usize,
}

pub fn lex(src: &str) -> Result<Vec<Token>> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line, mut col) = (0usize, 1usize, 1usize);
    macro_rules! err {
        ($l:expr, $c:expr, $($a:tt)*) => { return Err(Error::Parse { msg: format!($($a)*), line: $l, col: $c }) };
    }
    while i < b.len() {
        let c = b[i];
        let (tl, tc) = (line, col);
        let adv = |n: usize, i: &mut usize, col: &mut usize| {
            *i += n;
            *col += n;
        };
        if c == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if c == b' ' || c == b'\t' || c == b'\r' {
            adv(1, &mut i, &mut col);
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let mut j = i + 2;
            loop {
                if j + 1 >= b.len() {
                    err!(tl, tc, "unterminated block comment");
                }
                if b[j] == b'*' && b[j + 1] == b'/' {
                    break;
                }
                j += 1;
            }
            for &ch in &b[i..j + 2] {
                if ch == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
            }
            i = j + 2;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            let w = &src[s..i];
            col += i - s;
            out.push(Token { tok: Tok::Word(w.to_string(), w.to_ascii_uppercase()), line: tl, col: tc });
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let s = i;
            let mut is_float = false;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i < b.len() && b[i] == b'.' {
                is_float = true;
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                    is_float = true;
                }
            }
            let text = &src[s..i];
            col += i - s;
            let tok = if is_float {
                match text.parse::<f64>() {
                    Ok(f) if f.is_finite() => Tok::Float(f),
                    _ => err!(tl, tc, "invalid number '{text}'"),
                }
            } else {
                match text.parse::<i64>() {
                    Ok(v) => Tok::Int(v),
                    // Integers beyond i64 degrade to REAL, like other SQL engines.
                    Err(_) => Tok::Float(text.parse::<f64>().unwrap_or(f64::MAX)),
                }
            };
            out.push(Token { tok, line: tl, col: tc });
            continue;
        }
        if c == b'\'' || c == b'"' {
            let q = c;
            let mut j = i + 1;
            let mut buf = Vec::new();
            loop {
                if j >= b.len() {
                    err!(tl, tc, "unterminated {}", if q == b'\'' { "string literal" } else { "quoted identifier" });
                }
                if b[j] == q {
                    if b.get(j + 1) == Some(&q) {
                        buf.push(q);
                        j += 2;
                        continue;
                    }
                    break;
                }
                buf.push(b[j]);
                j += 1;
            }
            let s = String::from_utf8(buf).map_err(|_| Error::Parse { msg: "invalid utf-8".into(), line: tl, col: tc })?;
            for &ch in &b[i..=j] {
                if ch == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
            }
            i = j + 1;
            out.push(Token { tok: if q == b'\'' { Tok::Str(s) } else { Tok::Quoted(s) }, line: tl, col: tc });
            continue;
        }
        if c == b'?' {
            adv(1, &mut i, &mut col);
            out.push(Token { tok: Tok::Param(None), line: tl, col: tc });
            continue;
        }
        if c == b'$' {
            let s = i + 1;
            let mut j = s;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j == s {
                err!(tl, tc, "expected digits after '$'");
            }
            let n: usize = src[s..j].parse().map_err(|_| Error::Parse { msg: "bad parameter number".into(), line: tl, col: tc })?;
            if n == 0 {
                err!(tl, tc, "parameter numbers start at 1");
            }
            col += j - i;
            i = j;
            out.push(Token { tok: Tok::Param(Some(n)), line: tl, col: tc });
            continue;
        }
        let two = if i + 1 < b.len() { &src.as_bytes()[i..i + 2] } else { &b[i..i + 1] };
        let sym: Option<(&'static str, usize)> = match two {
            b"<>" => Some(("<>", 2)),
            b"!=" => Some(("<>", 2)),
            b"<=" => Some(("<=", 2)),
            b">=" => Some((">=", 2)),
            b"||" => Some(("||", 2)),
            b"==" => Some(("=", 2)),
            _ => match c {
                b'(' => Some(("(", 1)),
                b')' => Some((")", 1)),
                b',' => Some((",", 1)),
                b'.' => Some((".", 1)),
                b';' => Some((";", 1)),
                b'*' => Some(("*", 1)),
                b'+' => Some(("+", 1)),
                b'-' => Some(("-", 1)),
                b'/' => Some(("/", 1)),
                b'%' => Some(("%", 1)),
                b'=' => Some(("=", 1)),
                b'<' => Some(("<", 1)),
                b'>' => Some((">", 1)),
                _ => None,
            },
        };
        match sym {
            Some((s, n)) => {
                adv(n, &mut i, &mut col);
                out.push(Token { tok: Tok::Sym(s), line: tl, col: tc });
            }
            None => {
                let ch = src[i..].chars().next().unwrap();
                err!(tl, tc, "unexpected character '{ch}'");
            }
        }
    }
    out.push(Token { tok: Tok::Eof, line, col });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexes_basic_statement() {
        let t = lex("SELECT a, 'it''s', 1.5e2, $2 -- c\nFROM \"T x\"").unwrap();
        assert!(matches!(&t[0].tok, Tok::Word(_, u) if u == "SELECT"));
        assert!(t.iter().any(|x| x.tok == Tok::Str("it's".into())));
        assert!(t.iter().any(|x| x.tok == Tok::Float(150.0)));
        assert!(t.iter().any(|x| x.tok == Tok::Param(Some(2))));
        assert!(t.iter().any(|x| x.tok == Tok::Quoted("T x".into())));
        assert_eq!(t.iter().find(|x| matches!(&x.tok, Tok::Word(_, u) if u == "FROM")).unwrap().line, 2);
    }

    #[test]
    fn reports_position_of_errors() {
        match lex("SELECT 1\n  @") {
            Err(Error::Parse { line, col, .. }) => assert_eq!((line, col), (2, 3)),
            o => panic!("{o:?}"),
        }
        assert!(lex("'abc").is_err());
        assert!(lex("/* x").is_err());
    }
}
