//! Claim (CLAUDE.md, "Read-only mode"): the read-only guard accepts only read forms and
//! "the mutation scan ALWAYS runs" over the statement the server will execute, so no
//! statement whose code writes is accepted.

use super::gen::{self, Rendered, Tok, ENGINES, MSSQL_BATCH_WRITES};
use crate::script::TransactionEngine;
use crate::sqlguard::is_read_only_stmt;
use proptest::prelude::*;

/// A single statement that starts with `SELECT` (after optional leading comments), with
/// arbitrary filler and, on SQL Server, optionally a second statement in the batch.
pub(crate) fn guard_statement() -> impl Strategy<Value = (TransactionEngine, Rendered)> {
    (
        prop::sample::select(&ENGINES[..]),
        gen::leading_comments(),
        gen::guard_filler(),
        prop::option::weighted(0.15, 0..MSSQL_BATCH_WRITES.len()),
    )
        .prop_map(|(engine, lead, filler, batch)| {
            let mut out = Rendered::default();
            gen::render_into(&mut out, &lead, engine);
            gen::render_into(&mut out, &[Tok::Word("select"), Tok::Num(1)], engine);
            gen::render_into(&mut out, &filler, engine);
            // A second SQL Server statement in the same batch, no `;` (fixed gap 2).
            if let Some(i) = batch {
                gen::render_into(&mut out, &[Tok::MsBatchWrite(i)], engine);
            }
            (engine, out)
        })
}

proptest! {
    #![proptest_config(super::config(20_000))]

    #[test]
    fn read_only_guard_never_accepts_a_write((engine, stmt) in guard_statement()) {
        if stmt.writes() {
            prop_assert!(
                !is_read_only_stmt(&stmt.sql, engine),
                "{engine:?} accepted a write as read-only: {:?} (code words {:?})",
                stmt.sql,
                stmt.code_words,
            );
        }
    }
}
