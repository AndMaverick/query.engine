//! Expression evaluation: shared scalar kernels plus a row interpreter and a
//! column-at-a-time (vectorized) interpreter.

use super::expr::*;
use crate::batch::Batch;
use crate::error::{Error, Result};
use crate::sql::ast::BinOp;
use crate::value::*;
use std::cmp::Ordering;

pub fn truth(v: &Value) -> Result<Option<bool>> {
    match v {
        Value::Bool(b) => Ok(Some(*b)),
        Value::Null => Ok(None),
        other => Err(Error::type_err(format!("expected a boolean, found {}", other.data_type()))),
    }
}

fn from_truth(t: Option<bool>) -> Value {
    t.map(Value::Bool).unwrap_or(Value::Null)
}

fn overflow() -> Error {
    Error::Runtime("integer overflow".into())
}

pub fn arith(op: BinOp, a: &Value, b: &Value) -> Result<Value> {
    use Value::*;
    Ok(match (a, b) {
        (Null, _) | (_, Null) => Null,
        (Int(x), Int(y)) => match op {
            BinOp::Add => Int(x.checked_add(*y).ok_or_else(overflow)?),
            BinOp::Sub => Int(x.checked_sub(*y).ok_or_else(overflow)?),
            BinOp::Mul => Int(x.checked_mul(*y).ok_or_else(overflow)?),
            BinOp::Div => {
                if *y == 0 {
                    Null
                } else {
                    Int(x.checked_div(*y).ok_or_else(overflow)?)
                }
            }
            BinOp::Rem => {
                if *y == 0 {
                    Null
                } else {
                    Int(x.checked_rem(*y).ok_or_else(overflow)?)
                }
            }
            _ => unreachable!(),
        },
        (x, y) => {
            let (Some(x), Some(y)) = (x.as_f64(), y.as_f64()) else {
                return Err(Error::type_err(format!("cannot apply {} to {} and {}", op.symbol(), a.data_type(), b.data_type())));
            };
            match op {
                BinOp::Add => Value::real(x + y),
                BinOp::Sub => Value::real(x - y),
                BinOp::Mul => Value::real(x * y),
                BinOp::Div => {
                    if y == 0.0 {
                        Null
                    } else {
                        Value::real(x / y)
                    }
                }
                BinOp::Rem => return Err(Error::type_err("% requires integer operands")),
                _ => unreachable!(),
            }
        }
    })
}

pub fn apply_binary(op: BinOp, a: &Value, b: &Value) -> Result<Value> {
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => arith(op, a, b),
        BinOp::Concat => {
            if a.is_null() || b.is_null() {
                Ok(Value::Null)
            } else {
                let mut s = a.to_text();
                s.push_str(&b.to_text());
                Ok(Value::text(&s))
            }
        }
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => Ok(match a.sql_cmp(b) {
            None => Value::Null,
            Some(o) => Value::Bool(match op {
                BinOp::Eq => o == Ordering::Equal,
                BinOp::Ne => o != Ordering::Equal,
                BinOp::Lt => o == Ordering::Less,
                BinOp::Le => o != Ordering::Greater,
                BinOp::Gt => o == Ordering::Greater,
                _ => o != Ordering::Less,
            }),
        }),
        BinOp::NullSafeEq => Ok(Value::Bool(a.total_cmp(b) == Ordering::Equal)),
        BinOp::And => Ok(from_truth(match (truth(a)?, truth(b)?) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        })),
        BinOp::Or => Ok(from_truth(match (truth(a)?, truth(b)?) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        })),
    }
}

/// SQL LIKE with `%` and `_`, case sensitive.
pub fn like_match(text: &str, pat: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pat.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || (p[pi] != '%' && p[pi] == t[ti])) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

/// ROUND with SQLite's results: halves round away from zero and the decision uses the exact
/// binary value of `x`, so `round(0.075, 2)` is 0.07 because 0.075 is stored slightly below.
pub fn round_decimal(x: f64, n: usize) -> f64 {
    if !x.is_finite() || x.abs() >= 4503599627370496.0 {
        return x;
    }
    if n == 0 {
        return ((x + if x < 0.0 { -0.5 } else { 0.5 }) as i64) as f64;
    }
    // Exact decimal expansion with enough extra digits to see the digit after the cut.
    let s = format!("{:.*}", n + 25, x.abs());
    let (int_part, frac) = s.split_once('.').expect("fixed notation always has a point");
    let mut digits: Vec<u8> = int_part.bytes().chain(frac.bytes().take(n)).collect();
    if frac.as_bytes()[n] >= b'5' {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, b'1');
                break;
            }
            i -= 1;
            if digits[i] == b'9' {
                digits[i] = b'0';
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let int_len = digits.len() - n;
    let text = format!("{}.{}", String::from_utf8_lossy(&digits[..int_len]), String::from_utf8_lossy(&digits[int_len..]));
    let v: f64 = text.parse().unwrap_or(x.abs());
    if x < 0.0 { -v } else { v }
}

fn text_arg(v: &Value) -> String {
    v.to_text()
}

fn int_arg(v: &Value) -> Result<i64> {
    match v {
        Value::Int(i) => Ok(*i),
        Value::Real(r) => Ok(*r as i64),
        o => Err(Error::type_err(format!("expected an integer, found {}", o.data_type()))),
    }
}

pub fn substr(s: &str, start: i64, len: Option<i64>) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len() as i64;
    let (mut p1, mut p2, mut neg) = (start, len.unwrap_or(i64::MAX / 4), false);
    if p2 < 0 {
        p2 = -p2;
        neg = true;
    }
    if p1 < 0 {
        p1 += n;
        if p1 < 0 {
            p2 += p1;
            if p2 < 0 {
                p2 = 0;
            }
            p1 = 0;
        }
    } else if p1 > 0 {
        p1 -= 1;
    } else if p2 > 0 {
        p2 -= 1;
    }
    if neg {
        p1 -= p2;
        if p1 < 0 {
            p2 += p1;
            p1 = 0;
        }
    }
    if p1 >= n || p2 <= 0 {
        return String::new();
    }
    let end = (p1 + p2).min(n);
    chars[p1 as usize..end as usize].iter().collect()
}

fn trim_with(s: &str, set: Option<&str>, left: bool, right: bool) -> String {
    let pred = |c: char| match set {
        Some(set) => set.contains(c),
        None => c == ' ',
    };
    let mut r = s;
    if left {
        r = r.trim_start_matches(pred);
    }
    if right {
        r = r.trim_end_matches(pred);
    }
    r.to_string()
}

pub fn apply_scalar(f: ScalarFn, a: &[Value]) -> Result<Value> {
    use ScalarFn::*;
    match f {
        Coalesce => return Ok(a.iter().find(|v| !v.is_null()).cloned().unwrap_or(Value::Null)),
        Least | Greatest => {
            if a.iter().any(|v| v.is_null()) {
                return Ok(Value::Null);
            }
            let mut best = a[0].clone();
            for v in &a[1..] {
                let o = v.total_cmp(&best);
                if (f == Least && o == Ordering::Less) || (f == Greatest && o == Ordering::Greater) {
                    best = v.clone();
                }
            }
            return Ok(best);
        }
        NullIf => {
            return Ok(match a[0].sql_cmp(&a[1]) {
                Some(Ordering::Equal) => Value::Null,
                _ => a[0].clone(),
            });
        }
        _ => {}
    }
    if a.iter().any(|v| v.is_null()) {
        return Ok(Value::Null);
    }
    Ok(match f {
        Abs => match &a[0] {
            Value::Int(i) => Value::Int(i.checked_abs().ok_or_else(overflow)?),
            Value::Real(r) => Value::Real(r.abs()),
            o => return Err(Error::type_err(format!("abs() does not accept {}", o.data_type()))),
        },
        Length => Value::Int(text_arg(&a[0]).chars().count() as i64),
        Lower => Value::text(&text_arg(&a[0]).to_lowercase()),
        Upper => Value::text(&text_arg(&a[0]).to_uppercase()),
        Substr => {
            let len = if a.len() > 2 { Some(int_arg(&a[2])?) } else { None };
            Value::text(&substr(&text_arg(&a[0]), int_arg(&a[1])?, len))
        }
        Trim | Ltrim | Rtrim => {
            let set = a.get(1).map(text_arg);
            Value::text(&trim_with(&text_arg(&a[0]), set.as_deref(), f != Rtrim, f != Ltrim))
        }
        Replace => {
            let (s, from, to) = (text_arg(&a[0]), text_arg(&a[1]), text_arg(&a[2]));
            if from.is_empty() { Value::text(&s) } else { Value::text(&s.replace(&from, &to)) }
        }
        Round => {
            let x = a[0].as_f64().ok_or_else(|| Error::type_err("round() needs a number"))?;
            let n = if a.len() > 1 { int_arg(&a[1])?.clamp(0, 30) } else { 0 };
            Value::real(round_decimal(x, n as usize))
        }
        Instr => {
            let (h, n) = (text_arg(&a[0]), text_arg(&a[1]));
            match h.find(&n) {
                Some(b) => Value::Int(h[..b].chars().count() as i64 + 1),
                None => Value::Int(0),
            }
        }
        Coalesce | Least | Greatest | NullIf => unreachable!(),
    })
}

fn sub_result(s: &SubqueryExpr) -> Result<&SubResult> {
    s.cell.get().ok_or_else(|| Error::Runtime("subquery used before it was evaluated".into()))
}

fn eval_subquery(s: &SubqueryExpr, test: Option<Value>) -> Result<Value> {
    let r = sub_result(s)?;
    Ok(match (s.kind, r) {
        (SubKind::Scalar, SubResult::Scalar(v)) => v.clone(),
        (SubKind::Exists, SubResult::Exists(b)) => Value::Bool(*b != s.negated),
        (SubKind::In, SubResult::Set { values, has_null }) => {
            let t = test.unwrap_or(Value::Null);
            let found = if values.is_empty() && !*has_null {
                Some(false)
            } else if t.is_null() {
                None
            } else if values.contains(&GroupKey(vec![t])) {
                Some(true)
            } else if *has_null {
                None
            } else {
                Some(false)
            };
            from_truth(found.map(|f| f != s.negated))
        }
        _ => return Err(Error::Runtime("subquery result kind mismatch".into())),
    })
}

fn in_list_result(t: &Value, items: impl Iterator<Item = Value>, negated: bool) -> Value {
    if t.is_null() {
        return Value::Null;
    }
    let mut saw_null = false;
    for v in items {
        match t.sql_cmp(&v) {
            Some(Ordering::Equal) => return Value::Bool(!negated),
            None => saw_null = true,
            _ => {}
        }
    }
    if saw_null { Value::Null } else { Value::Bool(negated) }
}

/// Row-at-a-time evaluation.
pub fn eval(e: &Expr, row: &[Value]) -> Result<Value> {
    match e {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Column(i) => Ok(row[*i].clone()),
        Expr::OuterRef(_) => Err(Error::unsupported("correlated subquery reference could not be removed by the optimizer")),
        Expr::Not(x) => Ok(from_truth(truth(&eval(x, row)?)?.map(|b| !b))),
        Expr::Neg(x) => match eval(x, row)? {
            Value::Null => Ok(Value::Null),
            Value::Int(i) => Ok(Value::Int(i.checked_neg().ok_or_else(overflow)?)),
            Value::Real(r) => Ok(Value::Real(-r)),
            o => Err(Error::type_err(format!("cannot negate {}", o.data_type()))),
        },
        Expr::Binary { op: BinOp::And, left, right } => {
            let l = truth(&eval(left, row)?)?;
            if l == Some(false) {
                return Ok(Value::Bool(false));
            }
            let r = truth(&eval(right, row)?)?;
            Ok(from_truth(match (l, r) {
                (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }))
        }
        Expr::Binary { op: BinOp::Or, left, right } => {
            let l = truth(&eval(left, row)?)?;
            if l == Some(true) {
                return Ok(Value::Bool(true));
            }
            let r = truth(&eval(right, row)?)?;
            Ok(from_truth(match (l, r) {
                (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            }))
        }
        Expr::Binary { op, left, right } => apply_binary(*op, &eval(left, row)?, &eval(right, row)?),
        Expr::IsNull { expr, negated } => Ok(Value::Bool(eval(expr, row)?.is_null() != *negated)),
        Expr::InList { expr, list, negated } => {
            let t = eval(expr, row)?;
            let vals = list.iter().map(|x| eval(x, row)).collect::<Result<Vec<_>>>()?;
            Ok(in_list_result(&t, vals.into_iter(), *negated))
        }
        Expr::Like { expr, pattern, negated } => {
            let (t, p) = (eval(expr, row)?, eval(pattern, row)?);
            match (&t, &p) {
                (Value::Text(t), Value::Text(p)) => Ok(Value::Bool(like_match(t, p) != *negated)),
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                _ => Err(Error::type_err("LIKE needs text operands")),
            }
        }
        Expr::Case { whens, else_expr } => {
            for (c, t) in whens {
                if truth(&eval(c, row)?)? == Some(true) {
                    return eval(t, row);
                }
            }
            match else_expr {
                Some(e) => eval(e, row),
                None => Ok(Value::Null),
            }
        }
        Expr::Cast { expr, to } => eval(expr, row)?.cast(*to),
        Expr::Func { func: ScalarFn::Coalesce, args } => {
            for a in args {
                let v = eval(a, row)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        Expr::Func { func, args } => {
            let vals = args.iter().map(|a| eval(a, row)).collect::<Result<Vec<_>>>()?;
            apply_scalar(*func, &vals)
        }
        Expr::Subquery(s) => {
            let t = match &s.test {
                Some(t) => Some(eval(t, row)?),
                None => None,
            };
            eval_subquery(s, t)
        }
    }
}

fn eval_subset(e: &Expr, b: &Batch, idx: &[usize]) -> Result<Vec<Value>> {
    if idx.len() == b.len {
        eval_batch(e, b)
    } else {
        eval_batch(e, &b.select(idx))
    }
}

/// Column-at-a-time evaluation of `e` over every row of `b`.
pub fn eval_batch(e: &Expr, b: &Batch) -> Result<Vec<Value>> {
    let n = b.len;
    match e {
        Expr::Literal(v) => Ok(vec![v.clone(); n]),
        Expr::Column(i) => Ok(b.cols[*i].clone()),
        Expr::OuterRef(_) => Err(Error::unsupported("correlated subquery reference could not be removed by the optimizer")),
        Expr::Not(x) => eval_batch(x, b)?.iter().map(|v| Ok(from_truth(truth(v)?.map(|t| !t)))).collect(),
        Expr::Neg(_) | Expr::Cast { .. } | Expr::IsNull { .. } | Expr::Like { .. } => {
            type ValueFn = Box<dyn Fn(Value) -> Result<Value>>;
            let (x, f): (&Expr, ValueFn) = match e {
                Expr::Neg(x) => (x, Box::new(|v| eval(&Expr::Neg(Box::new(Expr::Literal(v))), &[]))),
                Expr::Cast { expr, to } => {
                    let to = *to;
                    (expr, Box::new(move |v| v.cast(to)))
                }
                Expr::IsNull { expr, negated } => {
                    let neg = *negated;
                    (expr, Box::new(move |v| Ok(Value::Bool(v.is_null() != neg))))
                }
                Expr::Like { expr, pattern, negated } => {
                    let (t, p) = (eval_batch(expr, b)?, eval_batch(pattern, b)?);
                    return t
                        .iter()
                        .zip(&p)
                        .map(|(t, p)| match (t, p) {
                            (Value::Text(t), Value::Text(p)) => Ok(Value::Bool(like_match(t, p) != *negated)),
                            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                            _ => Err(Error::type_err("LIKE needs text operands")),
                        })
                        .collect();
                }
                _ => unreachable!(),
            };
            eval_batch(x, b)?.into_iter().map(f).collect()
        }
        Expr::Binary { op: BinOp::And | BinOp::Or, left, right } => {
            let is_and = matches!(e, Expr::Binary { op: BinOp::And, .. });
            let l = eval_batch(left, b)?;
            // Evaluate the right operand only where the left one does not decide the result.
            let mut open = Vec::new();
            let mut out = Vec::with_capacity(n);
            for (i, v) in l.iter().enumerate() {
                let t = truth(v)?;
                if t == Some(!is_and) {
                    out.push(Value::Bool(!is_and));
                } else {
                    open.push(i);
                    out.push(from_truth(t));
                }
            }
            if !open.is_empty() {
                let r = eval_subset(right, b, &open)?;
                for (k, &i) in open.iter().enumerate() {
                    let lt = truth(&out[i])?;
                    let rt = truth(&r[k])?;
                    out[i] = apply_binary(if is_and { BinOp::And } else { BinOp::Or }, &from_truth(lt), &from_truth(rt))?;
                }
            }
            Ok(out)
        }
        Expr::Binary { op, left, right } => {
            let (l, r) = (eval_batch(left, b)?, eval_batch(right, b)?);
            l.iter().zip(&r).map(|(x, y)| apply_binary(*op, x, y)).collect()
        }
        Expr::InList { expr, list, negated } => {
            let t = eval_batch(expr, b)?;
            let items = list.iter().map(|x| eval_batch(x, b)).collect::<Result<Vec<_>>>()?;
            Ok((0..n).map(|i| in_list_result(&t[i], items.iter().map(|c| c[i].clone()), *negated)).collect())
        }
        Expr::Case { whens, else_expr } => {
            let mut out = vec![Value::Null; n];
            let mut remaining: Vec<usize> = (0..n).collect();
            for (c, t) in whens {
                if remaining.is_empty() {
                    break;
                }
                let cv = eval_subset(c, b, &remaining)?;
                let (mut hit, mut rest) = (Vec::new(), Vec::new());
                for (k, &i) in remaining.iter().enumerate() {
                    if truth(&cv[k])? == Some(true) { hit.push(i) } else { rest.push(i) }
                }
                if !hit.is_empty() {
                    let tv = eval_subset(t, b, &hit)?;
                    for (k, &i) in hit.iter().enumerate() {
                        out[i] = tv[k].clone();
                    }
                }
                remaining = rest;
            }
            if let (Some(el), false) = (else_expr, remaining.is_empty()) {
                let ev = eval_subset(el, b, &remaining)?;
                for (k, &i) in remaining.iter().enumerate() {
                    out[i] = ev[k].clone();
                }
            }
            Ok(out)
        }
        Expr::Func { func: ScalarFn::Coalesce, args } => {
            let mut out = vec![Value::Null; n];
            let mut remaining: Vec<usize> = (0..n).collect();
            for a in args {
                if remaining.is_empty() {
                    break;
                }
                let v = eval_subset(a, b, &remaining)?;
                let mut rest = Vec::new();
                for (k, &i) in remaining.iter().enumerate() {
                    if v[k].is_null() { rest.push(i) } else { out[i] = v[k].clone() }
                }
                remaining = rest;
            }
            Ok(out)
        }
        Expr::Func { func, args } => {
            let cols = args.iter().map(|a| eval_batch(a, b)).collect::<Result<Vec<_>>>()?;
            let mut buf = Vec::with_capacity(cols.len());
            (0..n)
                .map(|i| {
                    buf.clear();
                    buf.extend(cols.iter().map(|c| c[i].clone()));
                    apply_scalar(*func, &buf)
                })
                .collect()
        }
        Expr::Subquery(s) => {
            let t = match &s.test {
                Some(t) => Some(eval_batch(t, b)?),
                None => None,
            };
            (0..n).map(|i| eval_subquery(s, t.as_ref().map(|c| c[i].clone()))).collect()
        }
    }
}

/// Indices of rows for which the predicate is TRUE (NULL and FALSE are dropped).
pub fn select_true(pred: &Expr, b: &Batch) -> Result<Vec<usize>> {
    let v = eval_batch(pred, b)?;
    let mut out = Vec::new();
    for (i, x) in v.iter().enumerate() {
        if truth(x)? == Some(true) {
            out.push(i);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_matches_exact_binary_value() {
        assert_eq!(round_decimal(0.075, 2), 0.07);
        assert_eq!(round_decimal(0.125, 2), 0.13);
        assert_eq!(round_decimal(-0.125, 2), -0.13);
        assert_eq!(round_decimal(2.5, 0), 3.0);
        assert_eq!(round_decimal(-2.5, 0), -3.0);
        assert_eq!(round_decimal(1.005, 2), 1.0);
        assert_eq!(round_decimal(9.999, 2), 10.0);
        assert_eq!(round_decimal(123.456, 1), 123.5);
    }

    #[test]
    fn like_patterns() {
        assert!(like_match("hello", "h%o"));
        assert!(like_match("hello", "_ello"));
        assert!(like_match("hello", "%"));
        assert!(like_match("", "%"));
        assert!(!like_match("hello", "h%x"));
        assert!(!like_match("Hello", "hello"));
        assert!(like_match("a%b", "a_b"));
        assert!(like_match("abcabc", "%bc"));
        assert!(!like_match("abcabd", "%bc"));
    }

    #[test]
    fn substr_follows_documented_semantics() {
        assert_eq!(substr("abcdef", 2, Some(3)), "bcd");
        assert_eq!(substr("abcdef", -2, None), "ef");
        assert_eq!(substr("abcdef", 0, Some(2)), "a");
        assert_eq!(substr("abcdef", 3, Some(-2)), "ab");
        assert_eq!(substr("abc", 10, Some(2)), "");
        assert_eq!(substr("abc", -10, Some(8)), "a");
    }

    #[test]
    fn three_valued_logic() {
        let t = Value::Bool(true);
        let f = Value::Bool(false);
        let n = Value::Null;
        assert_eq!(apply_binary(BinOp::And, &n, &f).unwrap(), f);
        assert_eq!(apply_binary(BinOp::And, &n, &t).unwrap(), n);
        assert_eq!(apply_binary(BinOp::Or, &n, &t).unwrap(), t);
        assert_eq!(apply_binary(BinOp::Or, &n, &f).unwrap(), n);
        assert_eq!(apply_binary(BinOp::Eq, &n, &n).unwrap(), n);
        assert_eq!(apply_binary(BinOp::NullSafeEq, &n, &n).unwrap(), t);
    }

    #[test]
    fn division_and_overflow() {
        assert_eq!(arith(BinOp::Div, &Value::Int(7), &Value::Int(2)).unwrap(), Value::Int(3));
        assert_eq!(arith(BinOp::Div, &Value::Int(-7), &Value::Int(2)).unwrap(), Value::Int(-3));
        assert!(arith(BinOp::Div, &Value::Int(1), &Value::Int(0)).unwrap().is_null());
        assert!(arith(BinOp::Add, &Value::Int(i64::MAX), &Value::Int(1)).is_err());
        assert_eq!(arith(BinOp::Add, &Value::Int(1), &Value::Real(0.5)).unwrap(), Value::Real(1.5));
    }

    #[test]
    fn vectorized_and_scalar_agree_with_short_circuit() {
        // (x <> 0) AND (10 / x > 1) must not fail for x = 0 and must agree with row evaluation.
        let e = Expr::binary(
            BinOp::And,
            Expr::binary(BinOp::Ne, Expr::col(0), Expr::lit(Value::Int(0))),
            Expr::binary(BinOp::Gt, Expr::binary(BinOp::Div, Expr::lit(Value::Int(10)), Expr::col(0)), Expr::lit(Value::Int(1))),
        );
        let b = Batch::from_rows(vec![vec![Value::Int(0)], vec![Value::Int(2)], vec![Value::Int(20)], vec![Value::Null]], 1);
        let v = eval_batch(&e, &b).unwrap();
        for (i, got) in v.iter().enumerate() {
            assert_eq!(got, &eval(&e, &b.row(i)).unwrap());
        }
        assert_eq!(v[0], Value::Bool(false));
        assert_eq!(v[1], Value::Bool(true));
    }
}
