//! Recursive descent parser for the supported SQL dialect.
//!
//! Operator precedence follows SQLite (lowest to highest): OR, AND, NOT,
//! equality-class operators (`= <> IS IN LIKE BETWEEN`), relational (`< <= > >=`),
//! additive, multiplicative, `||`, unary sign.

use super::ast::*;
use super::lexer::{Tok, Token, lex};
use crate::error::{Error, Result};
use crate::value::{DataType, Value};

const MAX_DEPTH: usize = 128;
/// Upper bound on the depth of an expression tree built by left associative operator chains.
/// The tree is walked recursively by the planner, evaluator and destructor, so it must be bounded.
const MAX_CHAIN: usize = 1000;

const RESERVED: &[&str] = &[
    "SELECT", "FROM", "WHERE", "GROUP", "BY", "HAVING", "ORDER", "LIMIT", "OFFSET", "UNION", "INTERSECT", "EXCEPT", "JOIN", "INNER", "LEFT",
    "RIGHT", "FULL", "CROSS", "OUTER", "ON", "USING", "AS", "AND", "OR", "NOT", "IN", "IS", "NULL", "LIKE", "BETWEEN", "CASE", "WHEN", "THEN",
    "ELSE", "END", "EXISTS", "DISTINCT", "ALL", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "CREATE", "TABLE", "INDEX", "DROP",
    "OVER", "WITH", "NATURAL", "TRUE", "FALSE", "CAST", "NULLS", "ASC", "DESC", "PARTITION", "ROWS", "RANGE",
];

pub struct Parser {
    toks: Vec<Token>,
    pos: usize,
    next_param: usize,
    max_param: usize,
    explicit_params: bool,
    depth: usize,
    /// Operator nodes on the current path from the root of the expression being parsed.
    chain: usize,
}

/// Parse a script of one or more `;` separated statements.
pub fn parse_script(sql: &str) -> Result<Vec<Statement>> {
    let mut p = Parser::new(sql)?;
    let mut out = Vec::new();
    loop {
        while p.accept_sym(";") {}
        if p.at_eof() {
            break;
        }
        out.push(p.statement()?);
        if !p.at_eof() && !p.peek_sym(";") {
            return p.err("expected ';' or end of input");
        }
    }
    Ok(out)
}

/// Parse exactly one statement, returning it together with its parameter count.
pub fn parse_statement(sql: &str) -> Result<(Statement, usize)> {
    let mut p = Parser::new(sql)?;
    while p.accept_sym(";") {}
    if p.at_eof() {
        return p.err("empty statement");
    }
    let s = p.statement()?;
    while p.accept_sym(";") {}
    if !p.at_eof() {
        return p.err("unexpected trailing input; use a script for multiple statements");
    }
    Ok((s, p.max_param))
}

impl Parser {
    fn new(sql: &str) -> Result<Parser> {
        Ok(Parser { toks: lex(sql)?, pos: 0, next_param: 0, max_param: 0, explicit_params: false, depth: 0, chain: 0 })
    }
    fn cur(&self) -> &Token {
        &self.toks[self.pos]
    }
    fn at_eof(&self) -> bool {
        self.cur().tok == Tok::Eof
    }
    fn err<T>(&self, msg: &str) -> Result<T> {
        let t = self.cur();
        let found = match &t.tok {
            Tok::Eof => "end of input".to_string(),
            Tok::Word(w, _) => format!("'{w}'"),
            Tok::Quoted(w) => format!("\"{w}\""),
            Tok::Str(s) => format!("'{s}'"),
            Tok::Int(i) => i.to_string(),
            Tok::Float(f) => f.to_string(),
            Tok::Param(_) => "parameter".into(),
            Tok::Sym(s) => format!("'{s}'"),
        };
        Err(Error::Parse { msg: format!("{msg}, found {found}"), line: t.line, col: t.col })
    }
    fn bump(&mut self) -> Tok {
        let t = self.toks[self.pos].tok.clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }
    fn peek_kw(&self, kw: &str) -> bool {
        matches!(&self.cur().tok, Tok::Word(_, u) if u == kw)
    }
    fn peek_kw_at(&self, off: usize, kw: &str) -> bool {
        matches!(self.toks.get(self.pos + off).map(|t| &t.tok), Some(Tok::Word(_, u)) if u == kw)
    }
    fn accept_kw(&mut self, kw: &str) -> bool {
        if self.peek_kw(kw) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.accept_kw(kw) { Ok(()) } else { self.err(&format!("expected {kw}")) }
    }
    fn peek_sym(&self, s: &str) -> bool {
        matches!(&self.cur().tok, Tok::Sym(x) if *x == s)
    }
    fn accept_sym(&mut self, s: &str) -> bool {
        if self.peek_sym(s) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn expect_sym(&mut self, s: &str) -> Result<()> {
        if self.accept_sym(s) { Ok(()) } else { self.err(&format!("expected '{s}'")) }
    }
    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.err("expression or query nested too deeply");
        }
        Ok(())
    }
    fn leave(&mut self) {
        self.depth -= 1;
    }
    /// Account for one more operator node in a left associative chain.
    fn node(&mut self) -> Result<()> {
        self.node_weighted(1)
    }
    /// Relational nodes (joins, set operations) cost more stack per level than operators.
    fn node_weighted(&mut self, w: usize) -> Result<()> {
        self.chain += w;
        if self.chain > MAX_CHAIN {
            return self.err("expression has too many chained operators");
        }
        Ok(())
    }

    fn ident(&mut self) -> Result<String> {
        match self.cur().tok.clone() {
            Tok::Quoted(s) => {
                self.bump();
                Ok(s)
            }
            Tok::Word(w, u) if !RESERVED.contains(&u.as_str()) => {
                self.bump();
                Ok(w.to_ascii_lowercase())
            }
            _ => self.err("expected identifier"),
        }
    }
    fn ident_list(&mut self) -> Result<Vec<String>> {
        self.expect_sym("(")?;
        let mut v = vec![self.ident()?];
        while self.accept_sym(",") {
            v.push(self.ident()?);
        }
        self.expect_sym(")")?;
        Ok(v)
    }

    // ---------------------------------------------------------------- statements

    pub fn statement(&mut self) -> Result<Statement> {
        self.enter()?;
        let r = self.statement_inner();
        self.leave();
        r
    }

    fn statement_inner(&mut self) -> Result<Statement> {
        let u = match &self.cur().tok {
            Tok::Word(_, u) => u.clone(),
            Tok::Sym("(") => return Ok(Statement::Query(self.query()?)),
            _ => return self.err("expected a statement"),
        };
        match u.as_str() {
            "SELECT" | "WITH" | "VALUES" => Ok(Statement::Query(self.query()?)),
            "INSERT" => self.insert(),
            "UPDATE" => self.update(),
            "DELETE" => self.delete(),
            "CREATE" => self.create(),
            "DROP" => {
                self.bump();
                let is_table = if self.accept_kw("TABLE") {
                    true
                } else if self.accept_kw("INDEX") {
                    false
                } else {
                    return self.err("expected TABLE or INDEX");
                };
                let if_exists = if self.accept_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let name = self.ident()?;
                Ok(if is_table { Statement::DropTable { name, if_exists } } else { Statement::DropIndex { name, if_exists } })
            }
            "EXPLAIN" => {
                self.bump();
                let analyze = self.accept_kw("ANALYZE");
                let stmt = Box::new(self.statement()?);
                if matches!(*stmt, Statement::Explain { .. }) {
                    return self.err("nested EXPLAIN is not allowed");
                }
                Ok(Statement::Explain { analyze, stmt })
            }
            "BEGIN" => {
                self.bump();
                self.accept_kw("TRANSACTION");
                Ok(Statement::Begin)
            }
            "COMMIT" | "END" => {
                self.bump();
                self.accept_kw("TRANSACTION");
                Ok(Statement::Commit)
            }
            "ROLLBACK" => {
                self.bump();
                self.accept_kw("TRANSACTION");
                Ok(Statement::Rollback)
            }
            "ANALYZE" => {
                self.bump();
                if self.at_eof() || self.peek_sym(";") { Ok(Statement::Analyze(None)) } else { Ok(Statement::Analyze(Some(self.ident()?))) }
            }
            "SET" => {
                self.bump();
                let name = self.ident()?;
                if !self.accept_sym("=") && !self.accept_kw("TO") {
                    return self.err("expected '=' or TO");
                }
                let value = match self.bump() {
                    Tok::Word(w, _) => w.to_ascii_lowercase(),
                    Tok::Str(s) | Tok::Quoted(s) => s,
                    Tok::Int(i) => i.to_string(),
                    Tok::Float(f) => f.to_string(),
                    _ => return self.err("expected a setting value"),
                };
                Ok(Statement::Set { name, value })
            }
            "SHOW" => {
                self.bump();
                if self.accept_kw("TABLES") {
                    Ok(Statement::ShowTables)
                } else if self.accept_kw("INDEXES") {
                    Ok(Statement::ShowIndexes)
                } else {
                    self.err("expected TABLES or INDEXES")
                }
            }
            "DESCRIBE" => {
                self.bump();
                Ok(Statement::Describe(self.ident()?))
            }
            "PRAGMA" => {
                self.bump();
                let name = self.ident()?;
                let arg = if self.accept_sym("=") || self.accept_sym("(") {
                    let v = match self.bump() {
                        Tok::Word(w, _) => w,
                        Tok::Str(s) | Tok::Quoted(s) => s,
                        Tok::Int(i) => i.to_string(),
                        _ => return self.err("expected pragma argument"),
                    };
                    if self.peek_sym(")") {
                        self.bump();
                    }
                    Some(v)
                } else {
                    None
                };
                Ok(Statement::Pragma { name, arg })
            }
            _ => self.err("expected a statement"),
        }
    }

    fn create(&mut self) -> Result<Statement> {
        self.expect_kw("CREATE")?;
        let unique = self.accept_kw("UNIQUE");
        if self.accept_kw("INDEX") {
            let if_not_exists = self.if_not_exists()?;
            let name = self.ident()?;
            self.expect_kw("ON")?;
            let table = self.ident()?;
            let columns = self.ident_list()?;
            return Ok(Statement::CreateIndex(CreateIndex { name, table, columns, unique, if_not_exists }));
        }
        if unique {
            return self.err("expected INDEX after UNIQUE");
        }
        self.expect_kw("TABLE")?;
        let if_not_exists = self.if_not_exists()?;
        let name = self.ident()?;
        self.expect_sym("(")?;
        let mut ct = CreateTable { name, if_not_exists, columns: vec![], primary_key: vec![], unique: vec![] };
        loop {
            if self.peek_kw("PRIMARY") {
                self.bump();
                self.expect_kw("KEY")?;
                if !ct.primary_key.is_empty() {
                    return self.err("multiple primary keys");
                }
                ct.primary_key = self.ident_list()?;
            } else if self.peek_kw("UNIQUE") {
                self.bump();
                ct.unique.push(self.ident_list()?);
            } else {
                let c = self.column_def()?;
                if c.primary_key && (!ct.primary_key.is_empty() || ct.columns.iter().any(|x| x.primary_key)) {
                    return self.err("multiple primary keys");
                }
                ct.columns.push(c);
            }
            if !self.accept_sym(",") {
                break;
            }
        }
        self.expect_sym(")")?;
        if ct.columns.is_empty() {
            return self.err("a table needs at least one column");
        }
        Ok(Statement::CreateTable(ct))
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        if self.accept_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn data_type(&mut self) -> Result<DataType> {
        let w = match self.cur().tok.clone() {
            Tok::Word(_, u) => u,
            _ => return self.err("expected a type name"),
        };
        self.bump();
        let t = match w.as_str() {
            "INTEGER" | "INT" | "BIGINT" | "SMALLINT" | "TINYINT" => DataType::Int,
            "REAL" | "FLOAT" => DataType::Real,
            "DOUBLE" => {
                self.accept_kw("PRECISION");
                DataType::Real
            }
            "TEXT" | "VARCHAR" | "CHAR" | "STRING" => DataType::Text,
            "BOOLEAN" | "BOOL" => DataType::Bool,
            _ => {
                self.pos -= 1;
                return self.err("unknown type name");
            }
        };
        if self.accept_sym("(") {
            match self.bump() {
                Tok::Int(_) => {}
                _ => return self.err("expected a length"),
            }
            self.expect_sym(")")?;
        }
        Ok(t)
    }

    fn column_def(&mut self) -> Result<ColumnDef> {
        let name = self.ident()?;
        let ty = self.data_type()?;
        let mut c = ColumnDef { name, ty, not_null: false, primary_key: false, unique: false, default: None };
        loop {
            if self.accept_kw("NOT") {
                self.expect_kw("NULL")?;
                c.not_null = true;
            } else if self.accept_kw("NULL") {
            } else if self.accept_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                c.primary_key = true;
            } else if self.accept_kw("UNIQUE") {
                c.unique = true;
            } else if self.accept_kw("DEFAULT") {
                let neg = self.accept_sym("-");
                let v = match self.bump() {
                    Tok::Int(i) => Value::Int(if neg { -i } else { i }),
                    Tok::Float(f) => Value::Real(if neg { -f } else { f }),
                    Tok::Str(s) if !neg => Value::text(&s),
                    Tok::Word(_, u) if !neg && u == "NULL" => Value::Null,
                    Tok::Word(_, u) if !neg && u == "TRUE" => Value::Bool(true),
                    Tok::Word(_, u) if !neg && u == "FALSE" => Value::Bool(false),
                    _ => {
                        self.pos -= 1;
                        return self.err("DEFAULT must be a literal");
                    }
                };
                c.default = Some(v);
            } else {
                break;
            }
        }
        Ok(c)
    }

    fn insert(&mut self) -> Result<Statement> {
        self.expect_kw("INSERT")?;
        self.expect_kw("INTO")?;
        let table = self.ident()?;
        let mut columns = vec![];
        if self.peek_sym("(") && !self.peek_kw_at(1, "SELECT") {
            columns = self.ident_list()?;
        }
        let source = if self.peek_kw("VALUES") {
            self.bump();
            let mut rows = vec![self.expr_row()?];
            while self.accept_sym(",") {
                rows.push(self.expr_row()?);
            }
            InsertSource::Values(rows)
        } else {
            InsertSource::Query(Box::new(self.query()?))
        };
        Ok(Statement::Insert(Insert { table, columns, source }))
    }

    fn expr_row(&mut self) -> Result<Vec<Expr>> {
        self.expect_sym("(")?;
        let mut v = vec![self.expr()?];
        while self.accept_sym(",") {
            v.push(self.expr()?);
        }
        self.expect_sym(")")?;
        Ok(v)
    }

    fn update(&mut self) -> Result<Statement> {
        self.expect_kw("UPDATE")?;
        let table = self.ident()?;
        self.expect_kw("SET")?;
        let mut assignments = vec![];
        loop {
            let c = self.ident()?;
            self.expect_sym("=")?;
            assignments.push((c, self.expr()?));
            if !self.accept_sym(",") {
                break;
            }
        }
        let filter = if self.accept_kw("WHERE") { Some(self.expr()?) } else { None };
        Ok(Statement::Update(Update { table, assignments, filter }))
    }

    fn delete(&mut self) -> Result<Statement> {
        self.expect_kw("DELETE")?;
        self.expect_kw("FROM")?;
        let table = self.ident()?;
        let filter = if self.accept_kw("WHERE") { Some(self.expr()?) } else { None };
        Ok(Statement::Delete(Delete { table, filter }))
    }

    // ------------------------------------------------------------------- queries

    pub fn query(&mut self) -> Result<Query> {
        self.enter()?;
        let r = self.query_inner();
        self.leave();
        r
    }

    fn query_inner(&mut self) -> Result<Query> {
        let mut ctes = vec![];
        if self.accept_kw("WITH") {
            if self.peek_kw("RECURSIVE") {
                return Err(Error::unsupported("WITH RECURSIVE"));
            }
            loop {
                let name = self.ident()?;
                let columns = if self.peek_sym("(") { self.ident_list()? } else { vec![] };
                self.expect_kw("AS")?;
                self.expect_sym("(")?;
                let query = self.query()?;
                self.expect_sym(")")?;
                ctes.push(Cte { name, columns, query });
                if !self.accept_sym(",") {
                    break;
                }
            }
        }
        let base = self.chain;
        let mut body = self.set_operand()?;
        loop {
            let op = if self.accept_kw("UNION") {
                SetOpKind::Union
            } else if self.accept_kw("INTERSECT") {
                SetOpKind::Intersect
            } else if self.accept_kw("EXCEPT") {
                SetOpKind::Except
            } else {
                break;
            };
            let all = self.accept_kw("ALL");
            if !all {
                self.accept_kw("DISTINCT");
            }
            self.node_weighted(4)?;
            let right = self.set_operand()?;
            body = SetExpr::SetOp { op, all, left: Box::new(body), right: Box::new(right) };
        }
        self.chain = base;
        let mut order_by = vec![];
        if self.accept_kw("ORDER") {
            self.expect_kw("BY")?;
            order_by = self.order_items()?;
        }
        let (mut limit, mut offset) = (None, None);
        if self.accept_kw("LIMIT") {
            limit = Some(self.expr()?);
            if self.accept_kw("OFFSET") {
                offset = Some(self.expr()?);
            }
        } else if self.accept_kw("OFFSET") {
            offset = Some(self.expr()?);
        }
        Ok(Query { ctes, body, order_by, limit, offset })
    }

    fn order_items(&mut self) -> Result<Vec<OrderItem>> {
        let mut v = vec![];
        loop {
            let expr = self.expr()?;
            let desc = if self.accept_kw("DESC") {
                true
            } else {
                self.accept_kw("ASC");
                false
            };
            let nulls_first = if self.accept_kw("NULLS") {
                if self.accept_kw("FIRST") {
                    Some(true)
                } else if self.accept_kw("LAST") {
                    Some(false)
                } else {
                    return self.err("expected FIRST or LAST");
                }
            } else {
                None
            };
            v.push(OrderItem { expr, desc, nulls_first });
            if !self.accept_sym(",") {
                break;
            }
        }
        Ok(v)
    }

    fn set_operand(&mut self) -> Result<SetExpr> {
        if self.peek_sym("(") {
            self.bump();
            let q = self.query()?;
            self.expect_sym(")")?;
            return Ok(SetExpr::Nested(Box::new(q)));
        }
        if self.accept_kw("VALUES") {
            let mut rows = vec![self.expr_row()?];
            while self.accept_sym(",") {
                rows.push(self.expr_row()?);
            }
            return Ok(SetExpr::Values(rows));
        }
        self.select().map(|s| SetExpr::Select(Box::new(s)))
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_kw("SELECT")?;
        let distinct = if self.accept_kw("DISTINCT") {
            true
        } else {
            self.accept_kw("ALL");
            false
        };
        let mut items = vec![];
        loop {
            items.push(self.select_item()?);
            if !self.accept_sym(",") {
                break;
            }
        }
        let from = if self.accept_kw("FROM") { Some(self.from_clause()?) } else { None };
        let filter = if self.accept_kw("WHERE") { Some(self.expr()?) } else { None };
        let mut group_by = vec![];
        if self.accept_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.expr()?);
                if !self.accept_sym(",") {
                    break;
                }
            }
        }
        let having = if self.accept_kw("HAVING") { Some(self.expr()?) } else { None };
        Ok(Select { distinct, items, from, filter, group_by, having })
    }

    fn select_item(&mut self) -> Result<SelectItem> {
        if self.accept_sym("*") {
            return Ok(SelectItem::Wildcard);
        }
        if let (Some(Tok::Word(..) | Tok::Quoted(_)), Some(Tok::Sym(".")), Some(Tok::Sym("*"))) =
            (self.toks.get(self.pos).map(|t| &t.tok), self.toks.get(self.pos + 1).map(|t| &t.tok), self.toks.get(self.pos + 2).map(|t| &t.tok))
        {
            let t = self.ident()?;
            self.bump();
            self.bump();
            return Ok(SelectItem::QualifiedWildcard(t));
        }
        let expr = self.expr()?;
        let alias = self.opt_alias()?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn opt_alias(&mut self) -> Result<Option<String>> {
        if self.accept_kw("AS") {
            return Ok(Some(match self.cur().tok.clone() {
                Tok::Str(s) => {
                    self.bump();
                    s
                }
                _ => self.ident()?,
            }));
        }
        match &self.cur().tok {
            Tok::Quoted(_) => Ok(Some(self.ident()?)),
            Tok::Word(_, u) if !RESERVED.contains(&u.as_str()) => Ok(Some(self.ident()?)),
            _ => Ok(None),
        }
    }

    fn from_clause(&mut self) -> Result<FromItem> {
        let base = self.chain;
        let mut left = self.table_factor()?;
        loop {
            self.node_weighted(0)?;
            if self.accept_sym(",") {
                self.node_weighted(4)?;
                let right = self.table_factor()?;
                left = FromItem::Join { left: Box::new(left), right: Box::new(right), kind: JoinKind::Cross, constraint: JoinConstraint::None };
                continue;
            }
            if self.peek_kw("NATURAL") {
                return Err(Error::unsupported("NATURAL JOIN"));
            }
            let kind = if self.accept_kw("CROSS") {
                JoinKind::Cross
            } else if self.accept_kw("INNER") {
                JoinKind::Inner
            } else if self.accept_kw("LEFT") {
                self.accept_kw("OUTER");
                JoinKind::Left
            } else if self.accept_kw("RIGHT") {
                self.accept_kw("OUTER");
                JoinKind::Right
            } else if self.accept_kw("FULL") {
                self.accept_kw("OUTER");
                JoinKind::Full
            } else if self.peek_kw("JOIN") {
                JoinKind::Inner
            } else {
                break;
            };
            self.expect_kw("JOIN")?;
            self.node_weighted(4)?;
            let right = self.table_factor()?;
            let constraint = if self.accept_kw("ON") {
                JoinConstraint::On(self.expr()?)
            } else if self.accept_kw("USING") {
                JoinConstraint::Using(self.ident_list()?)
            } else {
                JoinConstraint::None
            };
            if kind != JoinKind::Cross && constraint == JoinConstraint::None {
                return self.err("JOIN requires ON or USING");
            }
            left = FromItem::Join { left: Box::new(left), right: Box::new(right), kind, constraint };
        }
        self.chain = base;
        Ok(left)
    }

    fn table_factor(&mut self) -> Result<FromItem> {
        if self.peek_sym("(") {
            self.bump();
            if self.peek_kw("SELECT") || self.peek_kw("WITH") || self.peek_kw("VALUES") || self.peek_sym("(") {
                let q = self.query()?;
                self.expect_sym(")")?;
                self.accept_kw("AS");
                let alias = self.ident().or_else(|_| self.err("a subquery in FROM needs an alias"))?;
                return Ok(FromItem::Subquery { query: Box::new(q), alias });
            }
            let inner = self.from_clause()?;
            self.expect_sym(")")?;
            return Ok(inner);
        }
        let name = self.ident()?;
        let alias = self.opt_alias()?;
        Ok(FromItem::Table { name, alias })
    }

    // --------------------------------------------------------------- expressions

    pub fn expr(&mut self) -> Result<Expr> {
        let base = self.chain;
        self.enter()?;
        let r = self.or_expr();
        self.leave();
        self.chain = base;
        r
    }

    fn or_expr(&mut self) -> Result<Expr> {
        let base = self.chain;
        let mut l = self.and_expr()?;
        while self.accept_kw("OR") {
            let r = self.and_expr()?;
            self.node()?;
            l = Expr::Binary { op: BinOp::Or, left: Box::new(l), right: Box::new(r) };
        }
        self.chain = base;
        Ok(l)
    }

    fn and_expr(&mut self) -> Result<Expr> {
        let base = self.chain;
        let mut l = self.not_expr()?;
        while self.accept_kw("AND") {
            let r = self.not_expr()?;
            self.node()?;
            l = Expr::Binary { op: BinOp::And, left: Box::new(l), right: Box::new(r) };
        }
        self.chain = base;
        Ok(l)
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.peek_kw("NOT") {
            self.bump();
            self.enter()?;
            let e = self.not_expr();
            self.leave();
            let e = e?;
            return Ok(match e {
                Expr::Exists { query, negated } => Expr::Exists { query, negated: !negated },
                e => Expr::Unary { op: UnOp::Not, expr: Box::new(e) },
            });
        }
        self.equality()
    }

    fn equality(&mut self) -> Result<Expr> {
        let base = self.chain;
        let mut l = self.relational()?;
        loop {
            if self.peek_sym("=") || self.peek_sym("<>") {
                let op = if self.peek_sym("=") { BinOp::Eq } else { BinOp::Ne };
                self.bump();
                let r = self.relational()?;
                self.node()?;
                l = Expr::Binary { op, left: Box::new(l), right: Box::new(r) };
            } else if self.accept_kw("IS") {
                let neg = self.accept_kw("NOT");
                if self.accept_kw("NULL") {
                    self.node()?;
                    l = Expr::IsNull { expr: Box::new(l), negated: neg };
                } else if self.accept_kw("DISTINCT") {
                    self.expect_kw("FROM")?;
                    let r = self.relational()?;
                    // a IS DISTINCT FROM b  ==  NOT (a IS NOT DISTINCT FROM b)
                    let eq = Expr::Binary { op: BinOp::NullSafeEq, left: Box::new(l), right: Box::new(r) };
                    self.node()?;
                    l = if neg { eq } else { Expr::Unary { op: UnOp::Not, expr: Box::new(eq) } };
                } else {
                    let r = self.relational()?;
                    let eq = Expr::Binary { op: BinOp::NullSafeEq, left: Box::new(l), right: Box::new(r) };
                    self.node()?;
                    l = if neg { Expr::Unary { op: UnOp::Not, expr: Box::new(eq) } } else { eq };
                }
            } else {
                let neg = self.peek_kw("NOT") && (self.peek_kw_at(1, "IN") || self.peek_kw_at(1, "LIKE") || self.peek_kw_at(1, "BETWEEN"));
                if neg {
                    self.bump();
                }
                if self.accept_kw("BETWEEN") {
                    let low = self.relational()?;
                    self.expect_kw("AND")?;
                    let high = self.relational()?;
                    self.node()?;
                    l = Expr::Between { expr: Box::new(l), low: Box::new(low), high: Box::new(high), negated: neg };
                } else if self.accept_kw("LIKE") {
                    let pattern = self.relational()?;
                    if self.peek_kw("ESCAPE") {
                        return Err(Error::unsupported("LIKE ... ESCAPE"));
                    }
                    self.node()?;
                    l = Expr::Like { expr: Box::new(l), pattern: Box::new(pattern), negated: neg };
                } else if self.accept_kw("IN") {
                    self.expect_sym("(")?;
                    if self.peek_kw("SELECT") || self.peek_kw("WITH") || self.peek_kw("VALUES") {
                        let q = self.query()?;
                        self.expect_sym(")")?;
                        self.node()?;
                        l = Expr::InSubquery { expr: Box::new(l), query: Box::new(q), negated: neg };
                    } else {
                        let mut list = vec![];
                        if !self.peek_sym(")") {
                            list.push(self.expr()?);
                            while self.accept_sym(",") {
                                list.push(self.expr()?);
                            }
                        }
                        self.expect_sym(")")?;
                        self.node()?;
                        l = Expr::InList { expr: Box::new(l), list, negated: neg };
                    }
                } else {
                    break;
                }
            }
        }
        self.chain = base;
        Ok(l)
    }

    fn relational(&mut self) -> Result<Expr> {
        let base = self.chain;
        let mut l = self.additive()?;
        loop {
            let op = match &self.cur().tok {
                Tok::Sym("<") => BinOp::Lt,
                Tok::Sym("<=") => BinOp::Le,
                Tok::Sym(">") => BinOp::Gt,
                Tok::Sym(">=") => BinOp::Ge,
                _ => break,
            };
            self.bump();
            let r = self.additive()?;
            self.node()?;
            l = Expr::Binary { op, left: Box::new(l), right: Box::new(r) };
        }
        self.chain = base;
        Ok(l)
    }

    fn additive(&mut self) -> Result<Expr> {
        let base = self.chain;
        let mut l = self.multiplicative()?;
        loop {
            let op = match &self.cur().tok {
                Tok::Sym("+") => BinOp::Add,
                Tok::Sym("-") => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let r = self.multiplicative()?;
            self.node()?;
            l = Expr::Binary { op, left: Box::new(l), right: Box::new(r) };
        }
        self.chain = base;
        Ok(l)
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        let base = self.chain;
        let mut l = self.concat()?;
        loop {
            let op = match &self.cur().tok {
                Tok::Sym("*") => BinOp::Mul,
                Tok::Sym("/") => BinOp::Div,
                Tok::Sym("%") => BinOp::Rem,
                _ => break,
            };
            self.bump();
            let r = self.concat()?;
            self.node()?;
            l = Expr::Binary { op, left: Box::new(l), right: Box::new(r) };
        }
        self.chain = base;
        Ok(l)
    }

    fn concat(&mut self) -> Result<Expr> {
        let base = self.chain;
        let mut l = self.unary()?;
        while self.accept_sym("||") {
            let r = self.unary()?;
            self.node()?;
            l = Expr::Binary { op: BinOp::Concat, left: Box::new(l), right: Box::new(r) };
        }
        self.chain = base;
        Ok(l)
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.peek_sym("-") || self.peek_sym("+") {
            let neg = self.peek_sym("-");
            self.bump();
            self.enter()?;
            let e = self.unary();
            self.leave();
            let e = e?;
            return Ok(match (neg, e) {
                (true, Expr::Literal(Value::Int(i))) if i != i64::MIN => Expr::Literal(Value::Int(-i)),
                (true, Expr::Literal(Value::Real(f))) => Expr::Literal(Value::Real(-f)),
                (n, e) => Expr::Unary { op: if n { UnOp::Neg } else { UnOp::Plus }, expr: Box::new(e) },
            });
        }
        self.primary()
    }

    fn param(&mut self, p: Option<usize>) -> Result<Expr> {
        let idx = match p {
            None => {
                if self.explicit_params {
                    return self.err("cannot mix '?' and '$n' parameters");
                }
                self.next_param += 1;
                self.next_param - 1
            }
            Some(n) => {
                if self.next_param > 0 {
                    return self.err("cannot mix '?' and '$n' parameters");
                }
                self.explicit_params = true;
                n - 1
            }
        };
        self.max_param = self.max_param.max(idx + 1);
        Ok(Expr::Param(idx))
    }

    fn primary(&mut self) -> Result<Expr> {
        let t = self.cur().tok.clone();
        match t {
            Tok::Int(i) => {
                self.bump();
                Ok(Expr::Literal(Value::Int(i)))
            }
            Tok::Float(f) => {
                self.bump();
                Ok(Expr::Literal(Value::Real(f)))
            }
            Tok::Str(s) => {
                self.bump();
                Ok(Expr::Literal(Value::text(&s)))
            }
            Tok::Param(p) => {
                self.bump();
                self.param(p)
            }
            Tok::Sym("(") => {
                self.bump();
                if self.peek_kw("SELECT") || self.peek_kw("WITH") || self.peek_kw("VALUES") {
                    let q = self.query()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Subquery(Box::new(q)));
                }
                let e = self.expr()?;
                self.expect_sym(")")?;
                Ok(e)
            }
            Tok::Quoted(_) => self.column_or_call(),
            Tok::Word(_, u) => match u.as_str() {
                "NULL" => {
                    self.bump();
                    Ok(Expr::Literal(Value::Null))
                }
                "TRUE" => {
                    self.bump();
                    Ok(Expr::Literal(Value::Bool(true)))
                }
                "FALSE" => {
                    self.bump();
                    Ok(Expr::Literal(Value::Bool(false)))
                }
                "EXISTS" => {
                    self.bump();
                    self.expect_sym("(")?;
                    let q = self.query()?;
                    self.expect_sym(")")?;
                    Ok(Expr::Exists { query: Box::new(q), negated: false })
                }
                "CASE" => self.case_expr(),
                "CAST" => {
                    self.bump();
                    self.expect_sym("(")?;
                    let e = self.expr()?;
                    self.expect_kw("AS")?;
                    let to = self.data_type()?;
                    self.expect_sym(")")?;
                    Ok(Expr::Cast { expr: Box::new(e), to })
                }
                _ => self.column_or_call(),
            },
            _ => self.err("expected an expression"),
        }
    }

    fn case_expr(&mut self) -> Result<Expr> {
        self.expect_kw("CASE")?;
        let operand = if self.peek_kw("WHEN") { None } else { Some(Box::new(self.expr()?)) };
        let mut whens = vec![];
        while self.accept_kw("WHEN") {
            let c = self.expr()?;
            self.expect_kw("THEN")?;
            whens.push((c, self.expr()?));
        }
        if whens.is_empty() {
            return self.err("CASE requires at least one WHEN");
        }
        let else_expr = if self.accept_kw("ELSE") { Some(Box::new(self.expr()?)) } else { None };
        self.expect_kw("END")?;
        Ok(Expr::Case { operand, whens, else_expr })
    }

    fn column_or_call(&mut self) -> Result<Expr> {
        // Function call: word '('
        if let Tok::Word(w, u) = self.cur().tok.clone() {
            if matches!(self.toks.get(self.pos + 1).map(|t| &t.tok), Some(Tok::Sym("("))) && !RESERVED.contains(&u.as_str()) {
                self.bump();
                self.bump();
                let name = w.to_ascii_lowercase();
                let (mut args, mut distinct, mut star) = (vec![], false, false);
                if self.accept_sym("*") {
                    star = true;
                } else if !self.peek_sym(")") {
                    distinct = self.accept_kw("DISTINCT");
                    if !distinct {
                        self.accept_kw("ALL");
                    }
                    args.push(self.expr()?);
                    while self.accept_sym(",") {
                        args.push(self.expr()?);
                    }
                }
                self.expect_sym(")")?;
                let over = if self.accept_kw("OVER") { Some(self.window_spec()?) } else { None };
                return Ok(Expr::Function { name, args, distinct, star, over });
            }
        }
        let mut parts = vec![self.ident()?];
        while self.peek_sym(".") {
            self.bump();
            parts.push(self.ident()?);
            if parts.len() > 2 {
                return self.err("qualified names have at most two parts");
            }
        }
        Ok(Expr::Column(parts))
    }

    fn window_spec(&mut self) -> Result<WindowSpec> {
        self.expect_sym("(")?;
        let mut partition_by = vec![];
        if self.accept_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                partition_by.push(self.expr()?);
                if !self.accept_sym(",") {
                    break;
                }
            }
        }
        let mut order_by = vec![];
        if self.accept_kw("ORDER") {
            self.expect_kw("BY")?;
            order_by = self.order_items()?;
        }
        let mut frame = None;
        let unit = if self.accept_kw("ROWS") {
            Some(FrameUnit::Rows)
        } else if self.accept_kw("RANGE") {
            Some(FrameUnit::Range)
        } else {
            None
        };
        if let Some(unit) = unit {
            let (start, end) = if self.accept_kw("BETWEEN") {
                let s = self.frame_bound()?;
                self.expect_kw("AND")?;
                (s, self.frame_bound()?)
            } else {
                (self.frame_bound()?, FrameBound::CurrentRow)
            };
            frame = Some(Frame { unit, start, end });
        }
        self.expect_sym(")")?;
        Ok(WindowSpec { partition_by, order_by, frame })
    }

    fn frame_bound(&mut self) -> Result<FrameBound> {
        if self.accept_kw("UNBOUNDED") {
            if self.accept_kw("PRECEDING") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            self.expect_kw("FOLLOWING")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        if self.accept_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(FrameBound::CurrentRow);
        }
        match self.bump() {
            Tok::Int(n) if n >= 0 => {
                if self.accept_kw("PRECEDING") {
                    Ok(FrameBound::Preceding(n as u64))
                } else {
                    self.expect_kw("FOLLOWING")?;
                    Ok(FrameBound::Following(n as u64))
                }
            }
            _ => {
                self.pos -= 1;
                self.err("expected a frame bound")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Statement {
        parse_statement(s).unwrap().0
    }

    #[test]
    fn parses_select_with_all_clauses() {
        let s = q("SELECT DISTINCT a, b+1 AS c FROM t x LEFT JOIN u ON x.a=u.a WHERE a>1 GROUP BY a HAVING count(*)>1 ORDER BY 1 DESC NULLS LAST LIMIT 5 OFFSET 2");
        match s {
            Statement::Query(q) => {
                assert!(q.limit.is_some() && q.offset.is_some());
                assert_eq!(q.order_by[0].nulls_first, Some(false));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn precedence_matches_documented_order() {
        // || binds tighter than *, which binds tighter than +
        let (s, _) = parse_statement("SELECT 1 + 2 * 3 || 4").unwrap();
        let Statement::Query(Query { body: SetExpr::Select(sel), .. }) = s else { panic!() };
        let SelectItem::Expr { expr, .. } = &sel.items[0] else { panic!() };
        let Expr::Binary { op: BinOp::Add, right, .. } = expr else { panic!("{expr:?}") };
        let Expr::Binary { op: BinOp::Mul, right: r2, .. } = &**right else { panic!() };
        assert!(matches!(&**r2, Expr::Binary { op: BinOp::Concat, .. }));
    }

    #[test]
    fn parameters_are_counted() {
        assert_eq!(parse_statement("SELECT ?, ?").unwrap().1, 2);
        assert_eq!(parse_statement("SELECT $2, $1").unwrap().1, 2);
        assert!(parse_statement("SELECT ?, $1").is_err());
    }

    #[test]
    fn error_positions_are_reported() {
        match parse_statement("SELECT 1 FROM\n  WHERE") {
            Err(Error::Parse { line, .. }) => assert_eq!(line, 2),
            o => panic!("{o:?}"),
        }
        assert!(parse_statement("SELECT (((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((1))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))))").is_err());
    }

    #[test]
    fn ddl_and_dml() {
        assert!(matches!(q("CREATE TABLE t (id INTEGER PRIMARY KEY, n TEXT NOT NULL DEFAULT 'x', UNIQUE (n))"), Statement::CreateTable(_)));
        assert!(matches!(q("INSERT INTO t (a,b) VALUES (1,'x'),(2,'y')"), Statement::Insert(_)));
        assert!(matches!(q("UPDATE t SET a = a + 1 WHERE b IS NULL"), Statement::Update(_)));
        assert!(matches!(q("EXPLAIN ANALYZE SELECT 1"), Statement::Explain { analyze: true, .. }));
        assert!(parse_script("SELECT 1; SELECT 2;; DELETE FROM t").unwrap().len() == 3);
    }

    #[test]
    fn unsupported_syntax_is_reported_as_such() {
        assert!(matches!(parse_statement("WITH RECURSIVE x AS (SELECT 1) SELECT * FROM x"), Err(Error::Unsupported(_))));
        assert!(matches!(parse_statement("SELECT * FROM a NATURAL JOIN b"), Err(Error::Unsupported(_))));
    }
}
