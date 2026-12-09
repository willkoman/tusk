//! Claim (CLAUDE.md, `db.rs`): `TextLimits`/`TextBudget` are the one accountant for
//! every text page; a page within budget is accepted and anything over any limit is
//! refused, incrementally.
//!
//! Property: a reference model written from the limits' definitions decides whether a
//! page fits; `TextBudget` must agree exactly, both for `check` (text bytes only) and
//! for `with_overhead` + `add_row` (container overhead charged as well). Limits are
//! drawn small so every boundary is reached; sums stay far below `usize::MAX`, so the
//! saturating arithmetic is not exercised here.

use crate::db::{TextBudget, TextLimits};
use proptest::prelude::*;
use std::mem::size_of;

type Row = Vec<Option<String>>;

/// `(rows, columns, cells, cell bytes, total bytes)`; `TextLimits` has no `Debug`, so
/// the strategy yields the tuple and `mk` builds the limits.
type Lims = (usize, usize, usize, usize, usize);

fn limits() -> impl Strategy<Value = Lims> {
    (0usize..6, 0usize..5, 0usize..14, 0usize..9, 0usize..48)
}

fn mk((max_rows, max_columns, max_cells, max_cell_bytes, max_total_bytes): Lims) -> TextLimits {
    TextLimits {
        max_rows,
        max_columns,
        max_cells,
        max_cell_bytes,
        max_total_bytes,
    }
}

fn value() -> impl Strategy<Value = Option<String>> {
    prop::option::weighted(0.8, "[a-zé]{0,10}")
}

fn page() -> impl Strategy<Value = (Vec<String>, Vec<Row>)> {
    prop::collection::vec("[a-z]{0,10}", 0..6).prop_flat_map(|columns| {
        let width = columns.len();
        // Mostly well-shaped rows, sometimes a ragged one.
        let row = prop_oneof![
            8 => prop::collection::vec(value(), width..=width),
            1 => prop::collection::vec(value(), 0..7),
        ];
        (Just(columns), prop::collection::vec(row, 0..7))
    })
}

/// Does the page fit, by the definitions of the limits alone?
fn model_fits(columns: &[String], rows: &[Row], l: TextLimits, overhead: bool) -> bool {
    if columns.len() > l.max_columns {
        return false;
    }
    let values = columns.iter().map(String::len).chain(
        rows.iter()
            .flat_map(|r| r.iter().flatten().map(String::len)),
    );
    let mut bytes = 0usize;
    for len in values {
        if len > l.max_cell_bytes {
            return false;
        }
        bytes += len;
    }
    if overhead {
        bytes += std::mem::size_of_val(columns);
        bytes += rows
            .iter()
            .map(|r| size_of::<Row>() + r.len() * size_of::<Option<String>>())
            .sum::<usize>();
    }
    let cells: usize = rows.iter().map(Vec::len).sum();
    rows.iter().all(|r| r.len() == columns.len())
        && rows.len() <= l.max_rows
        && cells <= l.max_cells
        && bytes <= l.max_total_bytes
}

fn budget_fits(columns: &[String], rows: &[Row], l: TextLimits, overhead: bool) -> bool {
    let budget = if overhead {
        TextBudget::with_overhead(columns, l)
    } else {
        TextBudget::new(columns, l)
    };
    let Ok(mut budget) = budget else {
        return false;
    };
    rows.iter().all(|row| budget.add_row(row).is_ok())
}

proptest! {
    #![proptest_config(super::config(20_000))]

    #[test]
    fn text_budget_accepts_exactly_the_pages_within_limits((columns, rows) in page(), l in limits()) {
        let l = mk(l);
        let model = model_fits(&columns, &rows, l, false);
        prop_assert_eq!(TextBudget::check(&columns, &rows, l).is_ok(), model);
        prop_assert_eq!(budget_fits(&columns, &rows, l, false), model);
    }

    #[test]
    fn retained_budget_accepts_exactly_the_pages_within_limits((columns, rows) in page(), l in limits()) {
        // Overhead sizes are tens of bytes, so scale the byte limit up to reach them.
        let l = mk((l.0, l.1, l.2, l.3, l.4 * 32));
        prop_assert_eq!(budget_fits(&columns, &rows, l, true), model_fits(&columns, &rows, l, true));
    }

    /// `check_rows` (a continuation page with no column names) takes its width from the
    /// first row and must then agree with the model over unnamed columns.
    #[test]
    fn check_rows_agrees_with_the_model((_, rows) in page(), l in limits()) {
        let l = mk(l);
        let width = rows.first().map_or(0, Vec::len);
        let columns = vec![String::new(); width];
        prop_assert_eq!(
            TextBudget::check_rows(&rows, l).is_ok(),
            model_fits(&columns, &rows, l, false)
        );
    }
}
