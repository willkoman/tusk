//! Concrete inputs the safety properties found that broke a stated claim, kept as
//! regressions. Every class below is fixed: the splitter, the read-only guard and the
//! editor now share one per-engine tokenizer (`sqllex`), which the lexer oracle
//! (`safety_props::oracle`, `driver_conformance::lexer_oracle`) checks against the
//! engines themselves. A NEW counterexample goes here as an `#[ignore]`d `gap_*` test
//! asserting the safe behaviour, until its fix lands.
//!
//! The `engine_reads_*` tests are NOT ignored: they ask the embedded engines how they
//! read the same inputs, so they pin the oracle (the input really is two statements,
//! or really writes) rather than Tusk. Server engines were checked by hand with
//! `server-ground-truth.sh` (postgres:16, mysql:8, mssql/server:2022 containers);
//! the results are quoted on each test.

use crate::db::TransactionStatus;
use crate::query_plan::plan;
use crate::script::{effective_start_for, parse_for_engine, TransactionEngine as E};
use crate::sqlguard::is_read_only_stmt;
use rusqlite::fallible_iterator::FallibleIterator;

/// True when a read-only connection would refuse to plan `sql`.
fn refused_read_only(sql: &str, engine: E) -> bool {
    !matches!(
        plan(sql, engine, &TransactionStatus::default(), true),
        Ok(Some(_))
    )
}

/// How many statements the checked splitter makes of `sql`, a trailing comment-only
/// item not counted (None = refused).
fn items(sql: &str, engine: E) -> Option<usize> {
    parse_for_engine(sql, engine).ok().map(|v| {
        v.iter()
            .filter(|i| !matches!(i, crate::script::Item::Sql(s) if effective_start_for(s, engine).is_empty()))
            .count()
    })
}

/// How many statements SQLite itself reads in `sql`.
fn sqlite_statements(sql: &str) -> usize {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    // Preparing `drop table t` checks the schema, so the table must exist.
    conn.execute_batch("create table t(x int)").unwrap();
    let mut batch = rusqlite::Batch::new(&conn, sql);
    let mut n = 0;
    while batch.next().unwrap().is_some() {
        n += 1;
    }
    n
}

/// Does DuckDB, given `sql` as one batch, drop table `t`?
fn duckdb_drops_t(sql: &str) -> bool {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch("create table t(x int)").unwrap();
    conn.execute_batch(sql).unwrap();
    conn.prepare("select * from t").is_err()
}

// ---- Gap 1 (fixed): PostgreSQL/DuckDB `E'…'` escape strings ------------------------------
// `E'\\\''` is the string `\'`: the `\'` is an escaped quote. Tusk's lexers read
// `\\\` as plain text and the following `''` as a doubled quote, so the string
// "continues" over the `;` and the next statement.
// PostgreSQL 16, `psql -c` (one simple query): the DROP ran. With
// default_transaction_read_only=on the server refused it ("cannot execute DROP TABLE
// in a read-only transaction"), so PostgreSQL's own read-only belt holds.
const E_STRING: &str = r"select E'\\\''; drop table t; --'";

#[test]
fn engine_reads_e_string_as_two_statements() {
    assert!(duckdb_drops_t(E_STRING));
}

#[test]
fn e_string_is_not_merged() {
    for engine in [E::Postgres, E::DuckDb] {
        assert_eq!(items(E_STRING, engine), Some(2), "{engine:?}");
        assert!(refused_read_only(E_STRING, engine), "{engine:?}");
    }
}

// ---- Gap 2 (fixed): SQL Server batches need no `;` ----------------------------------
// SQL Server 2022, sqlcmd -Q (one batch): `SELECT 1 EXEC('DROP TABLE t')` returned 1
// and dropped t. SQL Server has no session read-only mode, so the client guard is the
// only defence (CLAUDE.md, "SQL Server has no session read-only flag"). Fixed by
// `sqlguard::MSSQL_STATEMENT_WORDS`.
#[test]
fn mssql_unseparated_statement_is_refused() {
    for sql in [
        "SELECT 1 EXEC('DROP TABLE t')",
        "SELECT 1 EXEC sp_executesql N'DELETE FROM t'",
        "SELECT 1 DBCC SHRINKDATABASE(0)",
        "SELECT 1 DENY SELECT ON t TO public",
        "SELECT 1 BACKUP DATABASE d TO DISK = 'c:\\d.bak'",
        "SELECT 1 RECEIVE * FROM q",
        "SELECT * FROM OPENQUERY(lnk, 'DELETE FROM t')",
        "SELECT 1 BEGIN TRAN",
        "SELECT 1 DISABLE TRIGGER ALL ON t",
    ] {
        assert!(!is_read_only_stmt(sql, E::MsSql), "{sql}");
        assert!(refused_read_only(sql, E::MsSql), "{sql}");
    }
}

// ---- Gap 3 (fixed): MySQL `--` needs whitespace to start a comment -----------------
// MySQL 8, session `SET SESSION TRANSACTION READ ONLY` (what Tusk sets): this wrote
// the file (content `2`, i.e. `1 - -1`); an INSERT on the same session got ER 1792.
// The guard's masker treats `--1 INTO OUTFILE …` as a comment.
const MYSQL_DASHDASH: &str = "SELECT 1 --1 INTO OUTFILE '/tmp/a.txt'";

#[test]
fn mysql_dash_dash_without_space_is_code() {
    assert!(!is_read_only_stmt(MYSQL_DASHDASH, E::MySql));
    assert!(refused_read_only(MYSQL_DASHDASH, E::MySql));
}

// ---- Gap 4 (fixed): `$` inside an identifier ------------------------------
// `x$t$` is an identifier on PostgreSQL, DuckDB, SQLite and MySQL; the guard's masker
// and the splitter read its `$t$` as a dollar-quote opener (MySQL's splitter never
// did; its masker did until the fix). PostgreSQL 16, one simple query: the DROP ran.
// MySQL 8 READ ONLY session: the OUTFILE was written.
const DOLLAR_IDENT: &str = "select 1 as x$t$; drop table t; -- $t$";
const MYSQL_DOLLAR_IDENT: &str = "SELECT 1 AS a$t$ INTO OUTFILE '/tmp/b.txt' -- $t$";

#[test]
fn engine_reads_dollar_identifier_as_code() {
    assert_eq!(sqlite_statements(DOLLAR_IDENT), 2);
    assert!(duckdb_drops_t(DOLLAR_IDENT));
}

#[test]
fn dollar_identifier_is_not_a_dollar_quote() {
    for engine in [E::Postgres, E::DuckDb, E::Sqlite] {
        assert_eq!(items(DOLLAR_IDENT, engine), Some(2), "{engine:?}");
        assert!(refused_read_only(DOLLAR_IDENT, engine), "{engine:?}");
    }
}

#[test]
fn mysql_dollar_identifier_is_not_a_dollar_quote() {
    assert!(!is_read_only_stmt(MYSQL_DOLLAR_IDENT, E::MySql));
    assert!(refused_read_only(MYSQL_DOLLAR_IDENT, E::MySql));
}

// ---- Gap 5 (fixed): PostgreSQL/DuckDB block comments nest ----------------------------------
// PostgreSQL 16, one simple query: the DROP ran.
const NESTED: &str = "select 1 /* /* */ ' */; drop table t; --'";

#[test]
fn engine_reads_nested_comment_as_two_statements() {
    assert!(duckdb_drops_t(NESTED));
}

#[test]
fn nested_comment_is_not_merged() {
    for engine in [E::Postgres, E::DuckDb] {
        assert_eq!(items(NESTED, engine), Some(2), "{engine:?}");
        assert!(refused_read_only(NESTED, engine), "{engine:?}");
    }
}

// ---- Gap 6 (fixed): SQLite `[…]` identifiers -----------------------------------------------
const SQLITE_BRACKET: &str = "select 1 as [']; drop table t; --'";

#[test]
fn engine_reads_sqlite_bracket_identifier() {
    assert_eq!(sqlite_statements(SQLITE_BRACKET), 2);
}

#[test]
fn sqlite_bracket_identifier_is_not_merged() {
    assert_eq!(items(SQLITE_BRACKET, E::Sqlite), Some(2));
    assert!(refused_read_only(SQLITE_BRACKET, E::Sqlite));
}

// ---- Gap 7 (fixed): MySQL `\'` (guard only) ------------------------------------------------
// Under MySQL's default sql_mode `'\\\''` is the string `\'`; the guard's masker reads
// on past it. The run path is NOT affected: the checked splitter refuses `\'` as
// ambiguous under NO_BACKSLASH_ESCAPES before the guard is consulted (pinned below).
const MYSQL_BACKSLASH: &str = r"SELECT 1 '\\\'' INTO OUTFILE '/tmp/c.txt' -- '";

#[test]
fn mysql_backslash_quote_in_guard() {
    assert!(!is_read_only_stmt(MYSQL_BACKSLASH, E::MySql));
}

#[test]
fn mysql_backslash_quote_is_refused_before_execution() {
    assert_eq!(items(MYSQL_BACKSLASH, E::MySql), None);
    assert!(refused_read_only(MYSQL_BACKSLASH, E::MySql));
}

// ---- Gap 8 (fixed, oracle only): an `E''` string as a DuckDB column alias ------------------
// Found 2026-12-22 by `oracle::duckdb_reads_every_script_the_way_tusk_does`, about one
// run in five. DuckDB nests comments, so the block comment swallows `zq0x0q; --` and
// the statement is `select 1 as E''`: DuckDB takes a string as an alias and, the string
// being empty, names the column `1`. Tusk tokenized it the same way (one statement, the
// marker is not a code word); what disagreed was the ORACLE's `alias_name`, which
// stripped one byte from each end of the token `E''` and predicted a column named `'`.
// Neither the splitter nor the read-only guard was wrong. `alias_name` now steps over
// the `E` prefix and reads the escapes, and predicts no name for an empty DuckDB string
// alias or for a numeric escape.
const DUCK_EMPTY_ESCAPE_ALIAS: &str = "select  1 as /*/**/ zq0x0q; --*/E''\n";

#[test]
fn engine_reads_duckdb_empty_escape_string_alias() {
    let engine = super::oracle::Duck::new()
        .reading(DUCK_EMPTY_ESCAPE_ALIAS)
        .unwrap();
    assert_eq!(engine, vec![vec!["1".to_string()]]);
    assert_eq!(items(DUCK_EMPTY_ESCAPE_ALIAS, E::DuckDb), Some(1));
}

#[test]
fn gap_8_oracle_reads_escape_string_aliases() {
    // (script, the column names DuckDB itself reports)
    let cases: [(&str, &str); 6] = [
        (DUCK_EMPTY_ESCAPE_ALIAS, "1"),
        ("select 1 as ''", "1"),
        ("select 1 as E'a\\'b'", "a'b"),
        ("select 1 as e'a''b'", "a'b"),
        ("select 1 as E'a\\nb'", "a\nb"),
        ("select 1 as E'\\x41'", "A"),
    ];
    for (sql, column) in cases {
        let engine = super::oracle::Duck::new().reading(sql).unwrap();
        assert_eq!(engine, vec![vec![column.to_string()]], "{sql}");
        let tusk = super::oracle::tusk_reading(sql, E::DuckDb);
        assert!(
            super::oracle::agrees(&tusk, &engine),
            "duckdb: {engine:?}\ntusk: {tusk:?}"
        );
    }
}
