//! Claim (CLAUDE.md, `query_plan.rs`): `plan` applies the read-only verdict once, before
//! execution, so on a read-only connection no script that writes is ever planned for
//! execution.
//!
//! Property: a script of 1–4 statements, each either a generated `SELECT` (which may
//! carry a write in code, see `guard.rs`) or a plain write, joined by `;`. If any
//! statement writes, `plan(.., read_only = true)` must not return a plan.

use super::gen::{self, Rendered, Tok, ENGINES};
use super::guard::guard_statement;
use crate::db::TransactionStatus;
use crate::query_plan::plan;
use crate::script::TransactionEngine;
use proptest::prelude::*;

const WRITES: &[&str] = &[
    "delete from t",
    "update t set x = 1",
    "insert into t values (1)",
    "drop table t",
    "create table t (x int)",
    "alter table t add y int",
    "truncate table t",
];

#[derive(Debug, Clone)]
enum Stmt {
    Read(String, bool),
    Write(&'static str),
}

fn script() -> impl Strategy<Value = (TransactionEngine, Vec<Stmt>)> {
    prop::sample::select(&ENGINES[..]).prop_flat_map(|engine| {
        let one = prop_oneof![
            3 => (gen::leading_comments(), gen::guard_filler()).prop_map(move |(lead, filler)| {
                let mut out = Rendered::default();
                gen::render_into(&mut out, &lead, engine);
                gen::render_into(&mut out, &[Tok::Word("select"), Tok::Num(1)], engine);
                gen::render_into(&mut out, &filler, engine);
                let writes = out.writes();
                Stmt::Read(out.sql, writes)
            }),
            1 => prop::sample::select(WRITES).prop_map(Stmt::Write),
        ];
        (Just(engine), prop::collection::vec(one, 1..5))
    })
}

proptest! {
    #![proptest_config(super::config(10_000))]

    #[test]
    fn plan_never_routes_a_write_on_a_read_only_connection((engine, stmts) in script()) {
        let writes = stmts.iter().any(|s| matches!(s, Stmt::Write(_) | Stmt::Read(_, true)));
        let sql = stmts
            .iter()
            .map(|s| match s {
                Stmt::Read(sql, _) => sql.as_str(),
                Stmt::Write(sql) => sql,
            })
            .collect::<Vec<_>>()
            .join(";\n");
        if writes {
            let planned = plan(&sql, engine, &TransactionStatus::default(), true);
            prop_assert!(
                !matches!(planned, Ok(Some(_))),
                "{engine:?} planned a write on a read-only connection: {sql:?}",
            );
        }
    }

    /// The single-statement form of the same claim, reusing the guard's generator
    /// (which includes SQL Server batches with a second, unseparated statement).
    #[test]
    fn plan_refuses_single_statement_writes((engine, stmt) in guard_statement()) {
        if stmt.writes() {
            let planned = plan(&stmt.sql, engine, &TransactionStatus::default(), true);
            prop_assert!(
                !matches!(planned, Ok(Some(_))),
                "{engine:?} planned a write on a read-only connection: {:?}",
                stmt.sql,
            );
        }
    }
}
