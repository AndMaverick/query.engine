//! Structured error type shared by every subsystem.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// Syntax error with 1-based line and column of the offending token.
    Parse { msg: String, line: usize, col: usize },
    /// Name resolution, arity or other semantic problem found while binding.
    Semantic(String),
    /// Static or dynamic type error.
    Type(String),
    /// NOT NULL / UNIQUE / PRIMARY KEY violation.
    Constraint(String),
    /// Catalog level problem (missing or duplicate objects).
    Catalog(String),
    /// Valid SQL that this engine deliberately does not implement.
    Unsupported(String),
    /// Runtime evaluation error such as integer overflow.
    Runtime(String),
    /// Memory budget or size limit exceeded.
    Resource(String),
    /// On-disk data failed a checksum or structural check.
    Corruption(String),
    /// Transaction state error.
    Txn(String),
    /// Authentication or authorization failure (network service).
    Auth(String),
    /// Malformed network message.
    Protocol(String),
    Io(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Stable machine readable error class.
    pub fn code(&self) -> &'static str {
        match self {
            Error::Parse { .. } => "PARSE",
            Error::Semantic(_) => "SEMANTIC",
            Error::Type(_) => "TYPE",
            Error::Constraint(_) => "CONSTRAINT",
            Error::Catalog(_) => "CATALOG",
            Error::Unsupported(_) => "UNSUPPORTED",
            Error::Runtime(_) => "RUNTIME",
            Error::Resource(_) => "RESOURCE",
            Error::Corruption(_) => "CORRUPTION",
            Error::Txn(_) => "TXN",
            Error::Auth(_) => "AUTH",
            Error::Protocol(_) => "PROTOCOL",
            Error::Io(_) => "IO",
        }
    }
    pub fn semantic(m: impl Into<String>) -> Error {
        Error::Semantic(m.into())
    }
    pub fn type_err(m: impl Into<String>) -> Error {
        Error::Type(m.into())
    }
    pub fn unsupported(m: impl Into<String>) -> Error {
        Error::Unsupported(m.into())
    }
    pub fn corrupt(m: impl Into<String>) -> Error {
        Error::Corruption(m.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Parse { msg, line, col } => write!(f, "syntax error at line {line}, column {col}: {msg}"),
            Error::Semantic(m) => write!(f, "semantic error: {m}"),
            Error::Type(m) => write!(f, "type error: {m}"),
            Error::Constraint(m) => write!(f, "constraint violation: {m}"),
            Error::Catalog(m) => write!(f, "catalog error: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::Runtime(m) => write!(f, "runtime error: {m}"),
            Error::Resource(m) => write!(f, "resource limit: {m}"),
            Error::Corruption(m) => write!(f, "corruption detected: {m}"),
            Error::Txn(m) => write!(f, "transaction error: {m}"),
            Error::Auth(m) => write!(f, "authentication error: {m}"),
            Error::Protocol(m) => write!(f, "protocol error: {m}"),
            Error::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
