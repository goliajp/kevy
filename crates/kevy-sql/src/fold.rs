//! `fold` — evaluate a table-free `SELECT` to literal rows.
//!
//! The V1 scalar-function face: `SELECT f(args…)`
//! with no FROM clause is a pure expression, and the whole probe
//! corpus' scalar block has exactly that shape. Evaluation delegates
//! to kevy-scalar; this module owns only the SYNTAX — function-call
//! grammar, literals, `::` casts, `INTERVAL` literals, the
//! `extract(field FROM x)` / `position(a IN b)` special forms, and
//! `+ - * /`.
//!
//! The clock never reaches kevy-scalar: `now()` / `current_timestamp`
//! / `current_date` are rewritten HERE to the literal the caller
//! supplies (the probe-08 precedent — spg pins its test clock the
//! same way). A statement with FROM/WHERE/anything wider is a named
//! refusal, not an error of this module's business: the caller routes
//! those to the plan face.

use crate::lex::{Tok, Token, lex};
use crate::{SqlError, fold_parse};
use kevy_scalar::Scalar;

/// One folded statement: the column values of the single result row.
/// Typed, not pre-rendered — the CLI prints PG text forms while the
/// probe runner follows sqllogictest's conventions (booleans as 1/0),
/// and neither should pay for the other's rendering.
///
/// ```
/// let f = kevy_sql::fold_select("SELECT lower('AB');", 0)?;
/// assert_eq!(f.columns, [kevy_sql::Scalar::Text("ab".into())]);
/// # Ok::<(), kevy_sql::SqlError>(())
/// ```
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Folded {
    /// One value per SELECT column.
    ///
    /// ```
    /// let f = kevy_sql::fold_select("SELECT 1 + 2, upper('a');", 0)?;
    /// assert_eq!(f.columns, [kevy_sql::Scalar::Int(3), kevy_sql::Scalar::Text("A".into())]);
    /// # Ok::<(), kevy_sql::SqlError>(())
    /// ```
    pub columns: Vec<kevy_scalar::Scalar>,
}

/// Evaluate a table-free `SELECT expr[, expr…];` against the given
/// clock (epoch microseconds). Refusals are [`SqlError`]s whose text
/// names the construct — never a silent wrong answer.
///
/// ```
/// let f = kevy_sql::fold_select("SELECT length('kevy') * 2;", 0)?;
/// assert_eq!(f.columns, [kevy_sql::Scalar::Int(8)]);
///
/// // a table query is refused by name rather than folded
/// let e = kevy_sql::fold_select("SELECT 1 FROM t;", 0).unwrap_err();
/// assert!(e.message.starts_with("FROM is not foldable"));
/// # Ok::<(), kevy_sql::SqlError>(())
/// ```
///
/// # Errors
///
/// Returns a [`SqlError`] at the offending token when `sql` does not lex,
/// does not start with `SELECT`, has an expression that does not parse or
/// fold to a constant, or has anything after the select list, such as a
/// `FROM` clause.
pub fn fold_select(sql: &str, now_micros: i64) -> Result<Folded, SqlError> {
    let toks = lex(sql)?;
    let mut p = Parser { t: &toks, i: 0, now: now_micros };
    p.expect_kw("select")?;
    let mut columns = Vec::new();
    loop {
        columns.push(p.expr()?);
        if !p.eat_sym(',') {
            break;
        }
    }
    p.eat_sym(';');
    let t = p.peek();
    if !matches!(t.tok, Tok::Eof) {
        return Err(SqlError::at(
            t.line,
            t.col,
            match &t.tok {
                Tok::Ident(w) if w == "from" => {
                    "FROM is not foldable — a table query compiles through the plan face; \
                     only table-free SELECT folds here"
                        .to_string()
                }
                other => format!("unexpected {other:?} after the select list"),
            },
        ));
    }
    Ok(Folded { columns })
}

pub(crate) struct Parser<'a> {
    pub(crate) t: &'a [Token],
    pub(crate) i: usize,
    pub(crate) now: i64,
}

impl<'a> Parser<'a> {
    pub(crate) fn peek(&self) -> &'a Token {
        &self.t[self.i.min(self.t.len() - 1)]
    }

    pub(crate) fn bump(&mut self) -> &'a Token {
        let t = &self.t[self.i.min(self.t.len() - 1)];
        self.i += 1;
        t
    }

    pub(crate) fn eat_sym(&mut self, c: char) -> bool {
        if matches!(self.peek().tok, Tok::Sym(s) if s == c) {
            self.i += 1;
            return true;
        }
        false
    }

    pub(crate) fn eat_kw(&mut self, kw: &str) -> bool {
        if matches!(&self.peek().tok, Tok::Ident(w) if w == kw) {
            self.i += 1;
            return true;
        }
        false
    }

    pub(crate) fn expect_kw(&mut self, kw: &str) -> Result<(), SqlError> {
        let t = self.peek();
        if self.eat_kw(kw) {
            return Ok(());
        }
        Err(SqlError::at(t.line, t.col, format!("expected {}", kw.to_uppercase())))
    }

    pub(crate) fn expect_sym(&mut self, c: char) -> Result<(), SqlError> {
        let t = self.peek();
        if self.eat_sym(c) {
            return Ok(());
        }
        Err(SqlError::at(t.line, t.col, format!("expected '{c}'")))
    }

    /// `expr := and_expr (OR and_expr)*` — the top of the operator
    /// pyramid (PG precedence: OR < AND < NOT < comparison < `||` <
    /// `+ -` < `* /`), three-valued logic in kevy-scalar.
    pub(crate) fn expr(&mut self) -> Result<Scalar, SqlError> {
        let mut acc = self.and_expr()?;
        loop {
            let at = self.peek();
            let (line, col) = (at.line, at.col);
            if !self.eat_kw("or") {
                return Ok(acc);
            }
            let rhs = self.and_expr()?;
            acc = kevy_scalar::logic_or(&acc, &rhs)
                .map_err(|e| SqlError::at(line, col, e.to_string()))?;
        }
    }

    fn and_expr(&mut self) -> Result<Scalar, SqlError> {
        let mut acc = self.not_expr()?;
        loop {
            let at = self.peek();
            let (line, col) = (at.line, at.col);
            if !self.eat_kw("and") {
                return Ok(acc);
            }
            let rhs = self.not_expr()?;
            acc = kevy_scalar::logic_and(&acc, &rhs)
                .map_err(|e| SqlError::at(line, col, e.to_string()))?;
        }
    }

    fn not_expr(&mut self) -> Result<Scalar, SqlError> {
        let at = self.peek();
        let (line, col) = (at.line, at.col);
        if self.eat_kw("not") {
            let v = self.not_expr()?;
            return kevy_scalar::logic_not(&v).map_err(|e| SqlError::at(line, col, e.to_string()));
        }
        self.cmp_expr()
    }

    /// One optional comparison: `concat (op concat)?` — SQL comparisons do
    /// not chain (`a < b < c` is a type error in PG too). The lexer
    /// already folds the two-character forms into single Op tokens.
    fn cmp_expr(&mut self) -> Result<Scalar, SqlError> {
        let lhs = self.concat_expr()?;
        let t = self.peek();
        let (line, col) = (t.line, t.col);
        let op: &str = match t.tok {
            Tok::Op(o @ ("=" | "<" | ">" | "<=" | ">=" | "<>" | "!=")) => o,
            _ => return Ok(lhs),
        };
        self.i += 1;
        let rhs = self.concat_expr()?;
        kevy_scalar::cmp_op(op, &lhs, &rhs).map_err(|e| SqlError::at(line, col, e.to_string()))
    }

    /// `add_expr := term (('+'|'-') term)*` — evaluated left to right;
    /// `* /` bind tighter, `||` looser (PG: `1 || 2 + 3` is `'15'`).
    fn add_expr(&mut self) -> Result<Scalar, SqlError> {
        let mut acc = self.term()?;
        loop {
            let t = self.peek();
            let op = match t.tok {
                Tok::Sym(c @ ('+' | '-')) => c,
                _ => return Ok(acc),
            };
            let (line, col) = (t.line, t.col);
            self.i += 1;
            let rhs = self.term()?;
            acc = kevy_scalar::binop(op, &acc, &rhs)
                .map_err(|e| SqlError::at(line, col, e.to_string()))?;
        }
    }

    /// `concat := add ('||' add)*` — SQL string concatenation with
    /// strict NULL propagation ('a' || NULL is NULL, unlike concat()).
    fn concat_expr(&mut self) -> Result<Scalar, SqlError> {
        let mut acc = self.add_expr()?;
        while matches!(self.peek().tok, Tok::Op("||")) {
            self.i += 1;
            let rhs = self.add_expr()?;
            acc = match (&acc, &rhs) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (a, b) => Scalar::Text(format!("{}{}", a.render(), b.render())),
            };
        }
        Ok(acc)
    }

    fn term(&mut self) -> Result<Scalar, SqlError> {
        let mut acc = fold_parse::primary(self)?;
        loop {
            let t = self.peek();
            let op = match t.tok {
                Tok::Sym(c @ ('*' | '/')) => c,
                _ => return Ok(acc),
            };
            let (line, col) = (t.line, t.col);
            self.i += 1;
            let rhs = fold_parse::primary(self)?;
            acc = kevy_scalar::binop(op, &acc, &rhs)
                .map_err(|e| SqlError::at(line, col, e.to_string()))?;
        }
    }
}
