//! The engines themselves as the oracle for `sqllex`.
//!
//! Each case is a script of `SELECT <value> AS <alias>, …` statements whose values,
//! aliases and the gaps between them are built from adversarial pieces (quotes,
//! comment markers, `\r`, `$t$`, `;`, backslashes, fake `AS zq9q` aliases). The
//! engine reports how many statements it read and the column names of each; Tusk's
//! reading of the same text (`tusk_reading`: split at `sqllex` `;` tokens, an alias
//! after every `AS` word) must agree exactly. Any difference means a comment, string
//! or name ends somewhere else for Tusk than for the engine.
//!
//! SQLite and DuckDB run in-process here; `driver_conformance` runs the same
//! generator against live PostgreSQL, MySQL and SQL Server servers.

use crate::script::TransactionEngine as E;
use crate::sqllex::{self, Kind};
use proptest::prelude::*;
use proptest::sample::select;

/// How Tusk reads one statement: the names after each `AS` word, and every code word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reading {
    aliases: Vec<String>,
    words: Vec<String>,
}

/// Each statement as Tusk reads `sql`.
pub(crate) fn tusk_reading(sql: &str, e: E) -> Vec<Reading> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut code: Vec<sqllex::Token> = Vec::new();
    let mut flush = |code: &mut Vec<sqllex::Token>| {
        if code.is_empty() {
            return;
        }
        let mut aliases = Vec::new();
        for (k, t) in code.iter().enumerate() {
            if t.kind == Kind::Word && b[t.start..t.end].eq_ignore_ascii_case(b"as") {
                // `None`: the engine's name for this alias is not predicted.
                if let Some(name) = code
                    .get(k + 1)
                    .and_then(|a| alias_name(&sql[a.start..a.end], a.kind, e))
                {
                    aliases.push(name);
                }
            }
        }
        let words = code
            .iter()
            .filter(|t| t.kind == Kind::Word)
            .map(|t| sql[t.start..t.end].to_ascii_lowercase())
            .collect();
        out.push(Reading { aliases, words });
        code.clear();
    };
    let mut all = Vec::new();
    code_tokens(b, 0, b.len(), e, &mut all);
    for t in all {
        if t.kind == Kind::Semi {
            flush(&mut code);
        } else {
            code.push(t);
        }
    }
    flush(&mut code);
    out
}

/// The code tokens of `b[from..to]`; a MySQL executable comment's body is code.
fn code_tokens(b: &[u8], from: usize, to: usize, e: E, out: &mut Vec<sqllex::Token>) {
    let b = &b[..to];
    let mut i = from;
    while i < to {
        let t = sqllex::token(b, i, e);
        match t.kind {
            Kind::Space | Kind::LineComment | Kind::BlockComment => {}
            Kind::ExecComment => {
                let (s, end) = sqllex::exec_body(b, &t);
                code_tokens(b, s, end, e, out);
            }
            _ => out.push(t),
        }
        i = t.end;
    }
}

/// The column name the engine gives an alias token, or `None` where it is not
/// predicted.
fn alias_name(text: &str, kind: Kind, e: E) -> Option<String> {
    if kind != Kind::QuotedIdent && kind != Kind::Str {
        return Some(text.to_ascii_lowercase());
    }
    if e == E::MySql && kind == Kind::Str {
        return Some(mysql_unescape(
            &text[1..text.len().saturating_sub(1).max(1)],
            text.as_bytes()[0],
        ));
    }
    // PostgreSQL / DuckDB `E'…'`: the token starts at the prefix, not at the quote.
    let b = text.as_bytes();
    if kind == Kind::Str && matches!(b, [b'e' | b'E', b'\'', ..]) {
        let name = escape_string_value(&text[2..text.len().saturating_sub(1).max(2)])?;
        // DuckDB ignores an empty string alias and names the column itself.
        return (!name.is_empty()).then_some(name);
    }
    let open = b[0];
    let close = if open == b'[' { ']' } else { open as char };
    let inner = &text[1..text.len().saturating_sub(1).max(1)];
    if open == b'[' && !inner.contains("]]") {
        return Some(inner.to_string());
    }
    let name = inner.replace(&format!("{close}{close}"), &close.to_string());
    if e == E::DuckDb && kind == Kind::Str && name.is_empty() {
        return None;
    }
    Some(name)
}

/// The value of an `E'…'` body: a doubled quote, and the backslash escapes that stand
/// for one fixed character. `None` for the numeric forms (octal, `\x`, `\u`, `\U`).
fn escape_string_value(inner: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                '0'..='7' | 'x' | 'u' | 'U' => return None,
                other => out.push(other),
            },
            '\'' => {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                }
                out.push('\'');
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// A MySQL string's value: `\x` escapes (`\%` and `\_` keep the backslash) and a
/// doubled quote.
fn mysql_unescape(inner: &str, quote: u8) -> String {
    let b = inner.as_bytes();
    let mut out = Vec::new();
    let mut k = 0;
    while k < b.len() {
        match b[k] {
            92 if k + 1 < b.len() => {
                let c = b[k + 1];
                match c {
                    b'n' => out.push(10),
                    b't' => out.push(9),
                    b'r' => out.push(13),
                    b'0' => out.push(0),
                    b'b' => out.push(8),
                    b'Z' => out.push(26),
                    b'%' | b'_' => out.extend([92, c]),
                    _ => out.push(c),
                }
                k += 2;
            }
            c if c == quote && b.get(k + 1) == Some(&quote) => {
                out.push(c);
                k += 2;
            }
            c => {
                out.push(c);
                k += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const PIECES: &[&str] = &[
    "'", "''", "\"", "`", "[", "]", "$", "$t$", "$$", "--", "-", "#", "/*", "*/", "*", "/", "\\",
    "\r", "\n", " ", ";", "e", "E'", "x", "zq9q", ",", " as ", "(", ")", ":", "@", "!", "1", "/*!",
    "\t",
];

fn junk() -> impl Strategy<Value = String> {
    proptest::collection::vec(select(PIECES), 0..7).prop_map(|v| v.concat())
}

#[derive(Debug, Clone)]
pub(crate) enum Val {
    Num,
    Str(String),
    EStr(String),
    Dollar(String),
    Raw(String),
}

#[derive(Debug, Clone)]
pub(crate) enum Alias {
    Bare,
    Double(String),
    Back(String),
    Bracket(String),
}

#[derive(Debug, Clone)]
pub(crate) enum Gap {
    None,
    Line(String),
    Block(String),
}

#[derive(Debug, Clone)]
pub(crate) struct Item {
    val: Val,
    alias: Alias,
    gaps: [Gap; 3],
}

fn gap() -> impl Strategy<Value = Gap> {
    prop_oneof![
        3 => Just(Gap::None),
        1 => junk().prop_map(Gap::Line),
        1 => junk().prop_map(Gap::Block),
    ]
}

fn item() -> impl Strategy<Value = Item> {
    let val = prop_oneof![
        2 => Just(Val::Num),
        2 => junk().prop_map(Val::Str),
        1 => junk().prop_map(Val::EStr),
        1 => junk().prop_map(Val::Dollar),
        1 => junk().prop_map(Val::Raw),
    ];
    let alias = prop_oneof![
        3 => Just(Alias::Bare),
        1 => junk().prop_map(Alias::Double),
        1 => junk().prop_map(Alias::Back),
        1 => junk().prop_map(Alias::Bracket),
    ];
    (val, alias, gap(), gap(), gap()).prop_map(|(val, alias, a, b, c)| Item {
        val,
        alias,
        gaps: [a, b, c],
    })
}

/// A script: statements of items, plus the gap after each `;`.
pub(crate) fn script() -> impl Strategy<Value = Vec<(Vec<Item>, Gap)>> {
    proptest::collection::vec((proptest::collection::vec(item(), 1..4), gap()), 1..4)
}

fn strip_all(s: &str, bad: &[&str]) -> String {
    let mut s = s.to_string();
    loop {
        let mut next = s.clone();
        for b in bad {
            next = next.replace(b, "");
        }
        if next == s {
            return s;
        }
        s = next;
    }
}

/// Render with the lexical rules each engine documents. Forms an engine lacks fall
/// back to ones it has; `Raw` values are deliberately anything at all.
pub(crate) fn render(script: &[(Vec<Item>, Gap)], e: E) -> String {
    let pg = matches!(e, E::Postgres | E::DuckDb);
    let gap = |g: &Gap| match g {
        Gap::None => " ".to_string(),
        // The comment text keeps any `\r`: where it ends a comment is under test.
        Gap::Line(t) => format!(" --{}\n", t.replace('\n', "")),
        Gap::Block(t) => {
            let bad: &[&str] = if pg || e == E::MsSql {
                &["*/", "/*"]
            } else {
                &["*/"]
            };
            let mut body = strip_all(t, bad);
            if e == E::MySql {
                // `/*!` is code on MySQL; keep comments plain.
                body = strip_all(&body, &["!"]);
                body = format!(" {body}");
            }
            format!(" /*{body}*/ ")
        }
    };
    let mut out = String::new();
    for (s, (items, after)) in script.iter().enumerate() {
        out.push_str("select ");
        for (j, it) in items.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push_str(&gap(&it.gaps[0]));
            match &it.val {
                Val::Num => out.push('1'),
                Val::Str(t) => {
                    let mut t = t.replace('\'', "''");
                    if e == E::MySql {
                        t = t.replace('\\', "\\\\");
                    }
                    out.push_str(&format!("'{t}'"));
                }
                Val::EStr(t) if pg => {
                    out.push_str(&format!(
                        "E'{}'",
                        t.replace('\\', "\\\\").replace('\'', "\\'")
                    ));
                }
                Val::Dollar(t) if pg => {
                    out.push_str(&format!("$q${}$q$", t.replace("$q$", "")));
                }
                Val::EStr(_) | Val::Dollar(_) => out.push('2'),
                Val::Raw(t) => out.push_str(t),
            }
            out.push_str(&gap(&it.gaps[1]));
            out.push_str("as");
            out.push_str(&gap(&it.gaps[2]));
            match &it.alias {
                Alias::Bare => out.push_str(&format!("zq{s}x{j}q")),
                Alias::Double(t) if e != E::MySql => {
                    out.push_str(&format!("\"n{}\"", t.replace('"', "\"\"")))
                }
                Alias::Back(t) if matches!(e, E::MySql | E::Sqlite) => {
                    out.push_str(&format!("`n{}`", t.replace('`', "``")))
                }
                Alias::Bracket(t) if e == E::Sqlite => {
                    out.push_str(&format!("[n{}]", t.replace(']', "")))
                }
                Alias::Bracket(t) if e == E::MsSql => {
                    out.push_str(&format!("[n{}]", t.replace(']', "]]")))
                }
                _ => out.push_str(&format!("zq{s}y{j}q")),
            }
        }
        out.push(';');
        out.push_str(&gap(after));
    }
    out
}

/// SQLite's reading: the statements `sqlite3_prepare`'s tail walk yields, and the
/// error that stopped it (statements before it are complete and would have run).
fn sqlite_reading(conn: &rusqlite::Connection, sql: &str) -> (Vec<Vec<String>>, bool) {
    use rusqlite::fallible_iterator::FallibleIterator;
    let mut batch = rusqlite::Batch::new(conn, sql);
    let mut out = Vec::new();
    loop {
        match batch.next() {
            Ok(Some(stmt)) => out.push(stmt.column_names().map(str::to_string).collect()),
            Ok(None) => return (out, false),
            Err(_) => return (out, true),
        }
    }
}

/// DuckDB's reading: `duckdb_extract_statements` (its parser over the whole text),
/// then each statement prepared and run for its column names.
pub(crate) struct Duck {
    db: duckdb::ffi::duckdb_database,
    conn: duckdb::ffi::duckdb_connection,
}

impl Duck {
    pub(crate) fn new() -> Self {
        use duckdb::ffi;
        let mut db: ffi::duckdb_database = std::ptr::null_mut();
        let mut conn: ffi::duckdb_connection = std::ptr::null_mut();
        // SAFETY: plain C API calls on out-pointers we own.
        unsafe {
            assert_eq!(
                ffi::duckdb_open(std::ptr::null(), &mut db),
                ffi::duckdb_state_DuckDBSuccess
            );
            assert_eq!(
                ffi::duckdb_connect(db, &mut conn),
                ffi::duckdb_state_DuckDBSuccess
            );
        }
        Duck { db, conn }
    }

    pub(crate) fn reading(&self, sql: &str) -> Result<Vec<Vec<String>>, String> {
        use duckdb::ffi;
        use std::ffi::{CStr, CString};
        let c = CString::new(sql).map_err(|e| e.to_string())?;
        // SAFETY: every handle is created here and destroyed before return.
        unsafe {
            let mut ext: ffi::duckdb_extracted_statements = std::ptr::null_mut();
            let count = ffi::duckdb_extract_statements(self.conn, c.as_ptr(), &mut ext);
            let mut result = Ok(Vec::new());
            if count == 0 {
                let err = ffi::duckdb_extract_statements_error(ext);
                if !err.is_null() {
                    result = Err(CStr::from_ptr(err).to_string_lossy().into_owned());
                }
            }
            for k in 0..count {
                let mut prep: ffi::duckdb_prepared_statement = std::ptr::null_mut();
                if ffi::duckdb_prepare_extracted_statement(self.conn, ext, k, &mut prep)
                    != ffi::duckdb_state_DuckDBSuccess
                {
                    ffi::duckdb_destroy_prepare(&mut prep);
                    result = Err(format!("statement {k} did not prepare"));
                    break;
                }
                let mut res: ffi::duckdb_result = std::mem::zeroed();
                let ok =
                    ffi::duckdb_execute_prepared(prep, &mut res) == ffi::duckdb_state_DuckDBSuccess;
                if ok {
                    let cols = (0..ffi::duckdb_column_count(&mut res))
                        .map(|j| {
                            CStr::from_ptr(ffi::duckdb_column_name(&mut res, j))
                                .to_string_lossy()
                                .into_owned()
                        })
                        .collect();
                    if let Ok(v) = result.as_mut() {
                        v.push(cols);
                    }
                } else {
                    result = Err(format!("statement {k} failed"));
                }
                ffi::duckdb_destroy_result(&mut res);
                ffi::duckdb_destroy_prepare(&mut prep);
                if !ok {
                    break;
                }
            }
            ffi::duckdb_destroy_extracted(&mut ext);
            result
        }
    }
}

impl Drop for Duck {
    fn drop(&mut self) {
        // SAFETY: handles from `new`, closed once.
        unsafe {
            duckdb::ffi::duckdb_disconnect(&mut self.conn);
            duckdb::ffi::duckdb_close(&mut self.db);
        }
    }
}

/// Does `engine` (column names per statement) read the script as Tusk does? The
/// statements must match one for one. Every name Tusk reads after an `AS` must be one
/// of the engine's columns, in order; and every marker column the engine reports
/// (`zq…q`: the generator's aliases and the fake ones hidden in its junk) must be a
/// code word to Tusk. (An engine also names a column after an un-aliased expression,
/// or after an implicit alias with no `AS`; neither is predicted, both are allowed.)
pub(crate) fn agrees(tusk: &[Reading], engine: &[Vec<String>]) -> bool {
    let marker = |c: &str| {
        let b = c.as_bytes();
        b.len() >= 4
            && c.starts_with("zq")
            && c.ends_with('q')
            && b[2..b.len() - 1]
                .iter()
                .all(|x| x.is_ascii_digit() || *x == b'x' || *x == b'y')
    };
    tusk.len() == engine.len()
        && tusk.iter().zip(engine).all(|(t, cols)| {
            let mut rest = cols.iter();
            t.aliases.iter().all(|a| rest.any(|c| c == a))
                && cols
                    .iter()
                    .filter(|c| marker(c))
                    .all(|c| t.words.contains(c))
        })
}

proptest! {
    #![proptest_config(super::config(3_000))]

    #[test]
    fn sqlite_reads_every_script_the_way_tusk_does(s in script()) {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for sql in [render(&s, E::Sqlite), render(&s, E::Postgres), render(&s, E::MySql)] {
            let (engine, failed) = sqlite_reading(&conn, &sql);
            let tusk = tusk_reading(&sql, E::Sqlite);
            if failed {
                prop_assert!(tusk.len() >= engine.len() && agrees(&tusk[..engine.len()], &engine),
                    "\n{sql:?}\nsqlite (then an error): {engine:?}\ntusk: {tusk:?}");
            } else {
                prop_assert!(agrees(&tusk, &engine), "\n{sql:?}\nsqlite: {engine:?}\ntusk: {tusk:?}");
            }
        }
    }

    #[test]
    fn duckdb_reads_every_script_the_way_tusk_does(s in script()) {
        // One database per case. (A thread-local one hangs at thread exit on Windows:
        // closing DuckDB joins its worker threads under the loader lock.)
        let duck = Duck::new();
        for sql in [render(&s, E::DuckDb), render(&s, E::Sqlite), render(&s, E::MySql)] {
            if std::env::var("TUSK_ORACLE_TRACE").is_ok() { eprintln!("DUCK {sql:?}"); }
            let engine = duck.reading(&sql);
            if let Ok(engine) = engine {
                let tusk = tusk_reading(&sql, E::DuckDb);
                prop_assert!(agrees(&tusk, &engine), "\n{sql:?}\nduckdb: {engine:?}\ntusk: {tusk:?}");
            }
        }
    }
}

/// Inputs each engine must ACCEPT and read exactly as Tusk does (a random case the
/// engine rejects proves nothing, so these pin the rules that matter).
#[test]
fn embedded_engines_read_the_pinned_cases_as_tusk_does() {
    let bs = '\u{5c}';
    let sqlite = [
        // SQLite ends a `--` comment at LF only: still two statements, not three.
        "select 1 as zq0x0q --x\r; select 9 as zq9q\n; select 2 as zq1x0q".to_string(),
        "select 1 as [a;b], 2 as zq0x0q; select 3 as zq1x0q".to_string(),
        "select 1 as x$t$; select 2 as zq1x0q --$t$".to_string(),
        "select $a(x;y) as zq0x0q; select 2 as zq1x0q".to_string(),
        "select 1 /* /* */ as zq0x0q; select 2 as zq1x0q".to_string(),
        format!("select '{bs}' as zq0x0q; select 2 as zq1x0q"),
        "select 1 as `a;``b`, 2 as zq0x0q; select 2 as zq1x0q".to_string(),
    ];
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for sql in &sqlite {
        let (engine, failed) = sqlite_reading(&conn, sql);
        assert!(!failed, "sqlite rejected {sql:?}");
        let tusk = tusk_reading(sql, E::Sqlite);
        assert!(
            agrees(&tusk, &engine),
            "{sql:?}\nsqlite: {engine:?}\ntusk: {tusk:?}"
        );
        assert_eq!(engine.len(), 2, "{sql:?}");
    }
    let duck = [
        "select 1 as zq0x0q --x\r; select 2 as zq1x0q".to_string(),
        format!("select E'{bs}'; select 9 as zq9q; --' as zq0x0q; select 2 as zq1x0q"),
        "select 1 /* /* */ ; select 9 as zq9q; */ as zq0x0q; select 2 as zq1x0q".to_string(),
        "select 1 as x$t$; select 2 as zq1x0q --$t$".to_string(),
        "select $é$;$é$ as zq0x0q; select 2 as zq1x0q".to_string(),
        "select $$ ; $$ as zq0x0q; select 2 as zq1x0q".to_string(),
        format!("select '{bs}' as zq0x0q; select 2 as zq1x0q"),
    ];
    for sql in &duck {
        let engine = Duck::new()
            .reading(sql)
            .unwrap_or_else(|e| panic!("duckdb rejected {sql:?}: {e}"));
        let tusk = tusk_reading(sql, E::DuckDb);
        assert!(
            agrees(&tusk, &engine),
            "{sql:?}\nduckdb: {engine:?}\ntusk: {tusk:?}"
        );
        assert_eq!(engine.len(), 2, "{sql:?}");
    }
}
