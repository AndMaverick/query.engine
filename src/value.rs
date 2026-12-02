//! Scalar values, data types, ordering, casting and the two binary codecs
//! (order preserving index keys and compact row records).

use crate::error::{Error, Result};
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataType {
    /// Type of an untyped NULL literal or an unbound parameter.
    Null,
    Bool,
    Int,
    Real,
    Text,
}

impl DataType {
    pub fn name(self) -> &'static str {
        match self {
            DataType::Null => "NULL",
            DataType::Bool => "BOOLEAN",
            DataType::Int => "INTEGER",
            DataType::Real => "REAL",
            DataType::Text => "TEXT",
        }
    }
    pub fn is_numeric(self) -> bool {
        matches!(self, DataType::Int | DataType::Real)
    }
    pub fn tag(self) -> u8 {
        match self {
            DataType::Null => 0,
            DataType::Bool => 1,
            DataType::Int => 2,
            DataType::Real => 3,
            DataType::Text => 4,
        }
    }
    pub fn from_tag(t: u8) -> Result<DataType> {
        Ok(match t {
            0 => DataType::Null,
            1 => DataType::Bool,
            2 => DataType::Int,
            3 => DataType::Real,
            4 => DataType::Text,
            _ => return Err(Error::corrupt(format!("bad data type tag {t}"))),
        })
    }
    /// Least common type of two types for comparison/CASE/UNION purposes.
    pub fn unify(a: DataType, b: DataType) -> Option<DataType> {
        use DataType::*;
        match (a, b) {
            (x, y) if x == y => Some(x),
            (Null, x) | (x, Null) => Some(x),
            (Int, Real) | (Real, Int) => Some(Real),
            _ => None,
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Text(Arc<str>),
}

pub type Row = Vec<Value>;

impl Value {
    pub fn text(s: &str) -> Value {
        Value::Text(Arc::from(s))
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn data_type(&self) -> DataType {
        match self {
            Value::Null => DataType::Null,
            Value::Bool(_) => DataType::Bool,
            Value::Int(_) => DataType::Int,
            Value::Real(_) => DataType::Real,
            Value::Text(_) => DataType::Text,
        }
    }
    /// Approximate heap footprint used by the memory accountant.
    pub fn mem_size(&self) -> usize {
        match self {
            Value::Text(s) => 24 + s.len(),
            _ => 24,
        }
    }
    /// Build a real, mapping non-finite results to NULL.
    pub fn real(f: f64) -> Value {
        if f.is_finite() { Value::Real(f) } else { Value::Null }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Real(r) => Some(*r),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Total order used for sorting, grouping, DISTINCT and indexes.
    /// NULL sorts first. Numbers compare by numeric value.
    pub fn total_cmp(&self, other: &Value) -> Ordering {
        use Value::*;
        match (self, other) {
            (Null, Null) => Ordering::Equal,
            (Null, _) => Ordering::Less,
            (_, Null) => Ordering::Greater,
            (Bool(a), Bool(b)) => a.cmp(b),
            (Int(a), Int(b)) => a.cmp(b),
            // -0.0 equals 0.0 (as in SQLite and IEEE comparison); non-finite values never occur in stored data.
            (Real(a), Real(b)) => a.partial_cmp(b).unwrap_or_else(|| a.total_cmp(b)),
            (Int(a), Real(b)) => cmp_int_real(*a, *b),
            (Real(a), Int(b)) => cmp_int_real(*b, *a).reverse(),
            (Text(a), Text(b)) => a.as_bytes().cmp(b.as_bytes()),
            // Cross-type fallbacks only occur for heterogeneous sets (never for typed columns).
            (a, b) => a.data_type().tag().cmp(&b.data_type().tag()),
        }
    }

    /// SQL comparison: `None` when either side is NULL.
    pub fn sql_cmp(&self, other: &Value) -> Option<Ordering> {
        if self.is_null() || other.is_null() { None } else { Some(self.total_cmp(other)) }
    }

    pub fn cast(&self, to: DataType) -> Result<Value> {
        use Value::*;
        if self.is_null() {
            return Ok(Null);
        }
        Ok(match (self, to) {
            (v, DataType::Null) => v.clone(),
            (Bool(_), DataType::Bool) | (Int(_), DataType::Int) | (Real(_), DataType::Real) | (Text(_), DataType::Text) => self.clone(),
            (Bool(b), DataType::Int) => Int(*b as i64),
            (Int(i), DataType::Bool) => Bool(*i != 0),
            (Real(r), DataType::Bool) => Bool(*r != 0.0),
            (Int(i), DataType::Real) => Real(*i as f64),
            (Bool(b), DataType::Real) => Real(*b as i64 as f64),
            (Real(r), DataType::Int) => Int(real_to_int(*r)),
            (Text(s), DataType::Int) => Int(parse_int_prefix(s)),
            (Text(s), DataType::Real) => Value::real(parse_real_prefix(s)),
            (Text(s), DataType::Bool) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" => Bool(true),
                "false" | "f" | "0" | "no" => Bool(false),
                _ => return Err(Error::Runtime(format!("cannot cast '{s}' to BOOLEAN"))),
            },
            (v, DataType::Text) => Value::text(&v.to_text()),
            (v, t) => return Err(Error::type_err(format!("cannot cast {} to {}", v.data_type(), t))),
        })
    }

    /// Canonical text rendering (used by CAST and `||`).
    pub fn to_text(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Real(r) => format_real(*r),
            Value::Text(s) => s.to_string(),
        }
    }
}

pub fn format_real(r: f64) -> String {
    let s = format!("{r}");
    if s.contains('.') || s.contains('e') || s.contains("inf") || s.contains("NaN") { s } else { format!("{s}.0") }
}

fn real_to_int(r: f64) -> i64 {
    if r.is_nan() {
        0
    } else if r >= 9.223_372_036_854_776e18 {
        i64::MAX
    } else if r <= -9.223_372_036_854_776e18 {
        i64::MIN
    } else {
        r as i64
    }
}

fn cmp_int_real(i: i64, r: f64) -> Ordering {
    if r.is_nan() {
        return Ordering::Greater;
    }
    if r >= 9.223_372_036_854_776e18 {
        return Ordering::Less;
    }
    if r < -9.223_372_036_854_776e18 {
        return Ordering::Greater;
    }
    let t = r.trunc();
    match i.cmp(&(t as i64)) {
        Ordering::Equal => {
            let frac = r - t;
            if frac > 0.0 {
                Ordering::Less
            } else if frac < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        o => o,
    }
}

/// Parse the longest leading integer (after optional whitespace and sign); 0 if none.
pub fn parse_int_prefix(s: &str) -> i64 {
    let t = s.trim_start();
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let ds = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == ds {
        return 0;
    }
    match t[..i].parse::<i64>() {
        Ok(v) => v,
        Err(_) => {
            if b[0] == b'-' { i64::MIN } else { i64::MAX }
        }
    }
}

/// Parse the longest leading decimal number; 0.0 if none.
pub fn parse_real_prefix(s: &str) -> f64 {
    let t = s.trim_start();
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut digits = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return 0.0;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let es = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > es {
            i = j;
        }
    }
    t[..i].parse::<f64>().unwrap_or(0.0)
}

impl PartialEq for Value {
    /// Structural equality (reals compare by bit pattern, so usable inside plans).
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Real(a), Value::Real(b)) => a.to_bits() == b.to_bits(),
            (Value::Text(a), Value::Text(b)) => a == b,
            _ => false,
        }
    }
}

/// Wrapper with SQL grouping semantics: NULLs are equal, 1 equals 1.0.
#[derive(Clone, Debug)]
pub struct GroupKey(pub Vec<Value>);

fn hash_value<H: Hasher>(v: &Value, h: &mut H) {
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => (1u8, *b).hash(h),
        Value::Int(i) => (2u8, *i).hash(h),
        Value::Real(r) => {
            if r.fract() == 0.0 && r.abs() < 9.0e18 {
                (2u8, *r as i64).hash(h)
            } else {
                (3u8, r.to_bits()).hash(h)
            }
        }
        Value::Text(s) => (4u8, s.as_bytes()).hash(h),
    }
}

impl Hash for GroupKey {
    fn hash<H: Hasher>(&self, h: &mut H) {
        for v in &self.0 {
            hash_value(v, h);
        }
    }
}
impl PartialEq for GroupKey {
    fn eq(&self, o: &Self) -> bool {
        self.0.len() == o.0.len() && self.0.iter().zip(&o.0).all(|(a, b)| a.total_cmp(b) == Ordering::Equal)
    }
}
impl Eq for GroupKey {}

pub fn hash_values(vs: &[Value]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for v in vs {
        hash_value(v, &mut h);
    }
    h.finish()
}

pub fn row_mem_size(r: &[Value]) -> usize {
    24 + r.iter().map(|v| v.mem_size()).sum::<usize>()
}

// ---------------------------------------------------------------------------
// Order preserving key encoding (memcmp order == Value::total_cmp order for
// values of one column type).
// ---------------------------------------------------------------------------

pub fn encode_key_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0x00),
        Value::Bool(b) => {
            out.push(0x01);
            out.push(*b as u8);
        }
        Value::Int(i) => {
            out.push(0x02);
            out.extend_from_slice(&((*i as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Real(r) => {
            out.push(0x03);
            // Normalise negative zero so equal values have equal keys.
            let bits = if *r == 0.0 { 0.0f64.to_bits() } else { r.to_bits() };
            let k = if bits >> 63 == 1 { !bits } else { bits ^ (1 << 63) };
            out.extend_from_slice(&k.to_be_bytes());
        }
        Value::Text(s) => {
            out.push(0x04);
            for &b in s.as_bytes() {
                if b == 0 {
                    out.extend_from_slice(&[0, 0xFF]);
                } else {
                    out.push(b);
                }
            }
            out.extend_from_slice(&[0, 1]);
        }
    }
}

pub fn encode_rowid(id: i64) -> [u8; 8] {
    ((id as u64) ^ (1 << 63)).to_be_bytes()
}
pub fn decode_rowid(b: &[u8]) -> i64 {
    (u64::from_be_bytes(b[..8].try_into().unwrap()) ^ (1 << 63)) as i64
}

/// Decode one key value, returning the remaining bytes.
pub fn decode_key_value(b: &[u8]) -> Result<(Value, &[u8])> {
    let bad = || Error::corrupt("truncated index key");
    let (&tag, rest) = b.split_first().ok_or_else(bad)?;
    Ok(match tag {
        0x00 => (Value::Null, rest),
        0x01 => (Value::Bool(*rest.first().ok_or_else(bad)? != 0), &rest[1..]),
        0x02 => {
            if rest.len() < 8 {
                return Err(bad());
            }
            (Value::Int(decode_rowid(rest)), &rest[8..])
        }
        0x03 => {
            if rest.len() < 8 {
                return Err(bad());
            }
            let k = u64::from_be_bytes(rest[..8].try_into().unwrap());
            let bits = if k >> 63 == 1 { k ^ (1 << 63) } else { !k };
            (Value::Real(f64::from_bits(bits)), &rest[8..])
        }
        0x04 => {
            let mut s = Vec::new();
            let mut i = 0;
            loop {
                let c = *rest.get(i).ok_or_else(bad)?;
                if c == 0 {
                    let n = *rest.get(i + 1).ok_or_else(bad)?;
                    i += 2;
                    if n == 1 {
                        break;
                    }
                    s.push(0);
                } else {
                    s.push(c);
                    i += 1;
                }
            }
            (Value::Text(Arc::from(String::from_utf8(s).map_err(|_| Error::corrupt("invalid utf8 in key"))?)), &rest[i..])
        }
        t => return Err(Error::corrupt(format!("bad key tag {t}"))),
    })
}

// ---------------------------------------------------------------------------
// Row record codec.
// ---------------------------------------------------------------------------

pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn get_varint(b: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let c = *b.get(*pos).ok_or_else(|| Error::corrupt("truncated varint"))?;
        *pos += 1;
        v |= ((c & 0x7F) as u64) << shift;
        if c & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
        if shift > 63 {
            return Err(Error::corrupt("varint overflow"));
        }
    }
}

fn zigzag(i: i64) -> u64 {
    ((i << 1) ^ (i >> 63)) as u64
}
fn unzigzag(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

pub fn encode_row(row: &[Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(row.len() * 4);
    put_varint(&mut out, row.len() as u64);
    for v in row {
        match v {
            Value::Null => out.push(0),
            Value::Int(i) => {
                out.push(1);
                put_varint(&mut out, zigzag(*i));
            }
            Value::Real(r) => {
                out.push(2);
                out.extend_from_slice(&r.to_le_bytes());
            }
            Value::Text(s) => {
                out.push(3);
                put_varint(&mut out, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
            Value::Bool(false) => out.push(4),
            Value::Bool(true) => out.push(5),
        }
    }
    out
}

/// Decode a row. When `wanted` is given, only those column positions are
/// materialised; other positions are left NULL and text payloads are skipped.
pub fn decode_row(b: &[u8], wanted: Option<&[bool]>) -> Result<Row> {
    let mut pos = 0;
    let n = get_varint(b, &mut pos)? as usize;
    let mut row = Vec::with_capacity(n);
    for i in 0..n {
        let keep = wanted.is_none_or(|w| w.get(i).copied().unwrap_or(false));
        let tag = *b.get(pos).ok_or_else(|| Error::corrupt("truncated row"))?;
        pos += 1;
        let v = match tag {
            0 => Value::Null,
            1 => {
                let u = get_varint(b, &mut pos)?;
                if keep { Value::Int(unzigzag(u)) } else { Value::Null }
            }
            2 => {
                let s = b.get(pos..pos + 8).ok_or_else(|| Error::corrupt("truncated real"))?;
                pos += 8;
                if keep { Value::Real(f64::from_le_bytes(s.try_into().unwrap())) } else { Value::Null }
            }
            3 => {
                let len = get_varint(b, &mut pos)? as usize;
                let s = b.get(pos..pos + len).ok_or_else(|| Error::corrupt("truncated text"))?;
                pos += len;
                if keep {
                    Value::Text(Arc::from(std::str::from_utf8(s).map_err(|_| Error::corrupt("invalid utf8 in row"))?))
                } else {
                    Value::Null
                }
            }
            4 => Value::Bool(false),
            5 => Value::Bool(true),
            t => return Err(Error::corrupt(format!("bad row tag {t}"))),
        };
        row.push(v);
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_real_comparison_is_exact() {
        assert_eq!(Value::Int(1).total_cmp(&Value::Real(1.0)), Ordering::Equal);
        assert_eq!(Value::Int(1).total_cmp(&Value::Real(1.5)), Ordering::Less);
        assert_eq!(Value::Int(2).total_cmp(&Value::Real(1.5)), Ordering::Greater);
        assert_eq!(Value::Int(-1).total_cmp(&Value::Real(-1.5)), Ordering::Greater);
        assert_eq!(Value::Int(i64::MAX).total_cmp(&Value::Real(9.3e18)), Ordering::Less);
        assert_eq!(Value::Real(0.5).total_cmp(&Value::Int(0)), Ordering::Greater);
    }

    #[test]
    fn cast_prefix_rules() {
        assert_eq!(Value::text("  42abc").cast(DataType::Int).unwrap(), Value::Int(42));
        assert_eq!(Value::text("abc").cast(DataType::Int).unwrap(), Value::Int(0));
        assert_eq!(Value::text("-3.7").cast(DataType::Int).unwrap(), Value::Int(-3));
        assert_eq!(Value::text("2.5e2x").cast(DataType::Real).unwrap(), Value::Real(250.0));
        assert_eq!(Value::Real(3.9).cast(DataType::Int).unwrap(), Value::Int(3));
        assert_eq!(Value::Real(-3.9).cast(DataType::Int).unwrap(), Value::Int(-3));
        assert_eq!(Value::Int(7).cast(DataType::Text).unwrap(), Value::text("7"));
        assert_eq!(Value::Real(2.0).cast(DataType::Text).unwrap(), Value::text("2.0"));
        assert!(Value::Null.cast(DataType::Int).unwrap().is_null());
    }

    #[test]
    fn group_key_treats_one_and_one_point_zero_alike() {
        let a = GroupKey(vec![Value::Int(1)]);
        let b = GroupKey(vec![Value::Real(1.0)]);
        assert_eq!(a, b);
        assert_eq!(hash_values(&a.0), hash_values(&b.0));
        assert_eq!(GroupKey(vec![Value::Null]), GroupKey(vec![Value::Null]));
    }
}
