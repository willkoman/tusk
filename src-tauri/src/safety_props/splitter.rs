//! Claim (CLAUDE.md, `script.rs`): `parse_for_engine` is the checked execution lexer;
//! a `;` inside a string, identifier, comment or dollar body is not a boundary, and a
//! real boundary is never missed, so two statements are never sent as one.
//!
//! Property: for N generated statements joined by real separators, if the checked parse
//! succeeds, each statement's unique code marker lands in exactly one item and no item
//! holds two markers. (A refusal is fail-closed and allowed; over-splitting one statement
//! is not a merge and is not checked here.)

use super::gen::{self, Rendered, Tok, ENGINES};
use crate::script::{parse_for_engine, Item, TransactionEngine};
use proptest::prelude::*;

fn marker(i: usize) -> String {
    format!("zq{i}q")
}

fn script() -> impl Strategy<Value = (TransactionEngine, usize, String)> {
    (
        prop::sample::select(&ENGINES[..]),
        prop::collection::vec((gen::leading_comments(), gen::neutral_filler()), 2..5),
        prop::collection::vec(0u8..4, 5),
    )
        .prop_map(|(engine, stmts, seps)| {
            let mut sql = String::new();
            let n = stmts.len();
            for (i, (lead, filler)) in stmts.into_iter().enumerate() {
                let mut out = Rendered::default();
                gen::render_into(&mut out, &lead, engine);
                gen::render_into(&mut out, &[Tok::Word("select")], engine);
                out.sql.push(' ');
                out.sql.push_str(&marker(i));
                gen::render_into(&mut out, &filler, engine);
                sql.push_str(&out.sql);
                if i + 1 < n {
                    sql.push_str(match (engine, seps[i]) {
                        (TransactionEngine::MsSql, 3) => "\nGO\n",
                        (_, 0) => ";",
                        (_, 1) => " ;\n",
                        (_, 2) => ";\n\n",
                        _ => " ; ",
                    });
                }
            }
            (engine, n, sql)
        })
}

proptest! {
    #![proptest_config(super::config(10_000))]

    #[test]
    fn parse_for_engine_never_merges_statements((engine, n, sql) in script()) {
        let Ok(items) = parse_for_engine(&sql, engine) else {
            return Ok(()); // refused: fail-closed
        };
        let texts: Vec<&str> = items
            .iter()
            .map(|item| match item {
                Item::Sql(s) => s.as_str(),
                Item::Copy { stmt, .. } => stmt.as_str(),
            })
            .collect();
        for text in &texts {
            let held = (0..n).filter(|i| text.contains(&marker(*i))).count();
            prop_assert!(held <= 1, "{engine:?} merged statements into one item {text:?}\nscript: {sql:?}");
        }
        for i in 0..n {
            let found = texts.iter().filter(|t| t.contains(&marker(i))).count();
            prop_assert_eq!(found, 1, "{:?} lost statement {} of {:?}", engine, i, sql);
        }
    }
}
