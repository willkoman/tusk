//! Property-based checks of the safety claims CLAUDE.md states as invariants.
//!
//! Each property compares production code against an oracle that does NOT reuse the
//! code under test (see `gen.rs`): the generator knows which tokens are code because
//! it chose them, and renders them with each engine's own lexical rules.
//!
//! - `guard`: `sqlguard::is_read_only_stmt` never accepts a statement whose code holds
//!   a write.
//! - `splitter`: `script::parse_for_engine` never merges two statements into one item.
//! - `plan`: `query_plan::plan` never routes a write on a read-only connection.
//! - `budget`: `db::TextBudget` accepts a page exactly when every limit holds.
//!
//! `counterexamples` pins concrete inputs these properties found that break a claim.
//! Those tests assert the SAFE behaviour, so they fail today; they are `#[ignore]`d so
//! the gates stay green until a fix is approved. Run them with
//! `cargo test --lib safety_props -- --ignored`.
//!
//! Case counts default to the values below; raise them with `PROPTEST_CASES=<n>`.

mod budget;
mod counterexamples;
mod gen;
mod guard;
pub(crate) mod oracle;
mod plan;
mod splitter;

use proptest::test_runner::Config;

/// Shared runner config: no regression files written into the tree (concrete
/// counterexamples live in `counterexamples.rs` instead).
pub(crate) fn config(cases: u32) -> Config {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(cases);
    Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    }
}
