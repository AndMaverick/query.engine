//! Blocking Rust client for the query.engine network server (see [`crate::server`] for the
//! protocol). One [`Client`] is one server connection and therefore one transaction scope.

use crate::error::{Error, Result};
use crate::server::auth_proof;
use crate::value::{Row, Value};
use crate::wire::{Response, response_from_json, value_to_json};
use serde_json::{Value as Json, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub struct Client {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    /// Server version string from the greeting.
    pub server_version: String,
}

impl Client {
    /// Connect and authenticate. `token` is required exactly when the server requires auth.
    pub fn connect(addr: impl ToSocketAddrs, token: Option<&str>) -> Result<Client> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        let writer = stream.try_clone()?;
        let mut c = Client { reader: BufReader::new(stream), writer, server_version: String::new() };
        let hello = c.read_json()?;
        if let Some(e) = hello.get("error") {
            return Err(crate::wire::error_from_json(e));
        }
        if hello.get("server").and_then(|s| s.as_str()) != Some("query.engine") {
            return Err(Error::Protocol("peer is not a query.engine server".into()));
        }
        if hello.get("protocol").and_then(|p| p.as_u64()) != Some(crate::wire::PROTOCOL_VERSION) {
            return Err(Error::Protocol("unsupported protocol version".into()));
        }
        c.server_version = hello.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if hello.get("auth").and_then(|a| a.as_str()) == Some("required") {
            let token = token.ok_or_else(|| Error::Auth("the server requires a token".into()))?;
            let nonce = hello.get("nonce").and_then(|n| n.as_str()).ok_or_else(|| Error::Protocol("greeting has no nonce".into()))?;
            c.send(&json!({"auth": auth_proof(nonce, token)}))?;
            let r = c.read_json()?;
            if let Some(e) = r.get("error") {
                return Err(crate::wire::error_from_json(e));
            }
        }
        Ok(c)
    }

    pub fn set_timeout(&self, t: Option<Duration>) -> Result<()> {
        self.writer.set_read_timeout(t)?;
        Ok(())
    }

    fn send(&mut self, j: &Json) -> Result<()> {
        let mut s = j.to_string();
        s.push('\n');
        self.writer.write_all(s.as_bytes())?;
        Ok(())
    }

    fn read_json(&mut self) -> Result<Json> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(Error::Protocol("connection closed by the server".into()));
        }
        serde_json::from_str(&line).map_err(|e| Error::Protocol(format!("invalid response: {e}")))
    }

    /// Run one statement with positional `?` parameters.
    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<Response> {
        self.send(&json!({"sql": sql, "params": params.iter().map(value_to_json).collect::<Vec<_>>()}))?;
        let j = self.read_json()?;
        response_from_json(&j)
    }

    /// Run one statement and return its rows.
    pub fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        match self.execute(sql, params)? {
            Response::Rows { rows, .. } => Ok(rows),
            _ => Ok(vec![]),
        }
    }

    /// Run several statements; stops at the first failure.
    pub fn script(&mut self, sql: &str) -> Result<Vec<Response>> {
        self.send(&json!({"script": sql}))?;
        let j = self.read_json()?;
        if let Some(e) = j.get("error") {
            return Err(crate::wire::error_from_json(e));
        }
        j.get("results").and_then(|r| r.as_array()).ok_or_else(|| Error::Protocol("response has no results".into()))?.iter().map(response_from_json).collect()
    }

    pub fn ping(&mut self) -> Result<()> {
        self.send(&json!({"op": "ping"}))?;
        let j = self.read_json()?;
        response_from_json(&j).map(|_| ())
    }

    /// Send a raw request object and return the raw response (for tools and tests).
    pub fn raw(&mut self, req: &Json) -> Result<Json> {
        self.send(req)?;
        self.read_json()
    }

    /// Send arbitrary text as one request line (it need not be valid JSON) and return the
    /// raw response. Intended for protocol tests and diagnostics.
    pub fn raw_text(&mut self, line: &str) -> Json {
        let mut l = line.to_string();
        l.push('\n');
        let _ = self.writer.write_all(l.as_bytes());
        self.read_json().unwrap_or(Json::Null)
    }

    pub fn close(mut self) {
        let _ = self.send(&json!({"op": "close"}));
        let _ = self.read_json();
    }
}
