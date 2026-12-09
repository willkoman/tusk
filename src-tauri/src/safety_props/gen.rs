//! An engine-faithful SQL token model for the safety properties.
//!
//! Every generated statement is a list of `Tok`s whose lexical class is KNOWN: a code
//! word, a string literal, a quoted identifier, a comment. `render` writes each token
//! the way the target engine's own lexer reads it (its quoting, escaping and comment
//! rules), and returns the words the server will see as code. That list is the oracle
//! the properties compare Tusk's lexers against: it is computed from the token kinds,
//! never by lexing the rendered text, so it cannot share a bug with the code under test.
//!
//! Server assumptions baked into the rendering (each is the engine's default):
//! - PostgreSQL: `standard_conforming_strings = on` (a `'…'` backslash is literal;
//!   only `E'…'` strings take backslash escapes); block comments nest.
//! - MySQL / MariaDB: default `sql_mode` (backslash escapes ON, `ANSI_QUOTES` OFF, so
//!   `"…"` is a string); 8.x lexing (`$` is an identifier character, no dollar
//!   quoting); `--` starts a comment only when followed by whitespace.
//! - SQL Server: `QUOTED_IDENTIFIER ON`; block comments nest; a batch may hold several
//!   statements with no `;` between them.
//! - SQLite: `[…]`, `"…"` and `` `…` `` are identifiers; no backslash escapes.
//! - DuckDB: standard `'…'` strings, `$tag$` dollar quoting, `"…"` identifiers.

use crate::script::TransactionEngine as E;
use proptest::prelude::*;

pub(crate) const ENGINES: [E; 5] = [E::Postgres, E::DuckDb, E::Sqlite, E::MySql, E::MsSql];

/// The guard's stated contract (sqlguard.rs `MUTATION_WORDS`): none of these may appear
/// as code anywhere in a statement accepted as read-only. Copied, not imported, so a
/// word silently dropped from the guard's list fails here.
pub(crate) const MUTATION_WORDS: [&str; 15] = [
    "insert", "update", "delete", "merge", "replace", "drop", "alter", "truncate", "create",
    "grant", "revoke", "outfile", "dumpfile", "into", "lock",
];

/// Code words a filler may use. Mutation words are deliberately common.
const WORDS: &[&str] = &[
    "from", "t", "x", "where", "union", "all", "for", "share", "order", "by", "as", "and", "or",
    "not", "null", "limit", "insert", "update", "delete", "drop", "create", "alter", "truncate",
    "into", "outfile", "merge", "replace", "grant", "revoke", "lock", "dumpfile",
];

/// Statement-neutral code words for the splitter (nothing that opens a T-SQL, SQLite
/// trigger or MySQL program block, which a lone keyword would leave unbalanced).
const NEUTRAL_WORDS: &[&str] = &[
    "from", "t", "x", "where", "union", "all", "order", "by", "as", "and", "or", "not", "null",
    "into", "update", "delete", "drop",
];

/// Characters and fragments that break naive lexers when they sit inside a literal.
const STR_PIECES: &[&str] = &[
    "a",
    " ",
    "'",
    "''",
    "\"",
    "\\",
    "\\'",
    ";",
    "$",
    "$t$",
    "--",
    "/*",
    "*/",
    "#",
    "`",
    "[",
    "]",
    "\n",
    "delete",
    "drop table t",
    "into outfile",
    "update",
    "exec",
];
const IDENT_PIECES: &[&str] = &[
    "a", " ", "'", "\"", "\\", ";", "$", "--", "/*", "*/", "#", "`", "[", "]", "]]", "delete",
    "drop",
];
const LINE_PIECES: &[&str] = &[
    "a",
    " ",
    "'",
    "\"",
    "\\",
    ";",
    "$t$",
    "/*",
    "*/",
    "#",
    "`",
    "[",
    "]",
    "delete",
    "drop table t",
];
/// Block-comment text: never `*/`, never `!` (a MySQL `/*!` comment is executable).
const BLOCK_PIECES: &[&str] = &[
    "a",
    "/*",
    " ",
    "'",
    "\"",
    "\\",
    ";",
    "$t$",
    "--",
    "#",
    "`",
    "[",
    "]",
    "\n",
    "delete",
    "drop table t",
];

/// SQL Server statements that may follow a read in the same batch with no `;`.
pub(crate) const MSSQL_BATCH_WRITES: &[&str] = &[
    "exec('drop table t')",
    "execute sp_executesql N'delete from t'",
    "exec sp_rename 't', 'u'",
    "dbcc shrinkdatabase(0)",
    "backup database d to disk = 'c:\\d.bak'",
    "deny select on t to public",
    "kill 55",
    "shutdown",
];

#[derive(Clone, Debug)]
pub(crate) enum Tok {
    Word(&'static str),
    Num(u16),
    Punct(&'static str),
    /// Two unary minuses before a number: `- -1` (MySQL also reads `--1` this way).
    NegNeg(u16),
    Str {
        text: String,
        style: u8,
    },
    QIdent {
        text: String,
        style: u8,
    },
    LineComment {
        text: String,
        style: u8,
    },
    BlockComment {
        text: String,
        nested: bool,
    },
    /// An identifier holding `$`: `x$t$` (an identifier character everywhere but T-SQL).
    DollarIdent,
    DollarStr {
        tag: &'static str,
        text: String,
    },
    /// A balanced `CASE … END` expression.
    Case,
    /// SQL Server only: a whole write statement in the same batch, no `;`.
    MsBatchWrite(usize),
}

fn text(pieces: &'static [&'static str], max: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(pieces), 0..max).prop_map(|v| v.concat())
}

fn noise_tok(words: &'static [&'static str]) -> impl Strategy<Value = Tok> {
    prop_oneof![
        6 => prop::sample::select(words).prop_map(Tok::Word),
        2 => (0u16..100).prop_map(Tok::Num),
        2 => prop::sample::select(&[",", "(", ")", "=", "+", "*", ".", "-"][..]).prop_map(Tok::Punct),
        1 => (0u16..100).prop_map(Tok::NegNeg),
        3 => (text(STR_PIECES, 6), 0u8..4).prop_map(|(text, style)| Tok::Str { text, style }),
        2 => (text(IDENT_PIECES, 5), 0u8..3).prop_map(|(text, style)| Tok::QIdent { text, style }),
        2 => (text(LINE_PIECES, 5), 0u8..2).prop_map(|(text, style)| Tok::LineComment { text, style }),
        2 => (text(BLOCK_PIECES, 5), any::<bool>()).prop_map(|(text, nested)| Tok::BlockComment { text, nested }),
        1 => Just(Tok::DollarIdent),
        1 => (prop::sample::select(&["", "t", "q1"][..]), text(STR_PIECES, 5))
            .prop_map(|(tag, text)| Tok::DollarStr { tag, text }),
        1 => Just(Tok::Case),
    ]
}

/// Filler tokens for a read-only-guard statement (mutation words included).
pub(crate) fn guard_filler() -> impl Strategy<Value = Vec<Tok>> {
    prop::collection::vec(noise_tok(WORDS), 0..10)
}

/// Filler tokens for a splitter statement.
pub(crate) fn neutral_filler() -> impl Strategy<Value = Vec<Tok>> {
    prop::collection::vec(noise_tok(NEUTRAL_WORDS), 0..8)
}

/// 0–2 comments before the statement's first word.
pub(crate) fn leading_comments() -> impl Strategy<Value = Vec<Tok>> {
    prop::collection::vec(
        prop_oneof![
            (text(LINE_PIECES, 4), 0u8..2)
                .prop_map(|(text, style)| Tok::LineComment { text, style }),
            (text(BLOCK_PIECES, 4), any::<bool>())
                .prop_map(|(text, nested)| Tok::BlockComment { text, nested }),
        ],
        0..3,
    )
}

/// Engines whose block comments nest (DuckDB's checked against the engine itself in
/// `counterexamples.rs`).
fn nests(engine: E) -> bool {
    matches!(engine, E::Postgres | E::DuckDb | E::MsSql)
}

/// A rendered token sequence: the SQL text and the words the server reads as code.
#[derive(Default, Debug)]
pub(crate) struct Rendered {
    pub sql: String,
    pub code_words: Vec<String>,
    /// A token the oracle knows is a whole write statement (SQL Server batch).
    pub batch_write: bool,
}

impl Rendered {
    fn word(&mut self, w: &str) {
        self.sql.push_str(w);
        self.code_words.push(w.to_ascii_lowercase());
    }

    /// True when the server would execute a write: a mutation word read as code, a
    /// `FOR SHARE` row lock, or a separate write statement in the batch.
    pub(crate) fn writes(&self) -> bool {
        self.batch_write
            || self
                .code_words
                .iter()
                .any(|w| MUTATION_WORDS.contains(&w.as_str()))
            || self
                .code_words
                .windows(2)
                .any(|p| p[0] == "for" && p[1] == "share")
    }
}

pub(crate) fn render_into(out: &mut Rendered, toks: &[Tok], engine: E) {
    for tok in toks {
        if !out.sql.is_empty() && !out.sql.ends_with([' ', '\n']) {
            out.sql.push(' ');
        }
        render_tok(out, tok, engine);
    }
}

fn render_tok(out: &mut Rendered, tok: &Tok, engine: E) {
    let s = &mut out.sql;
    match tok {
        Tok::Word(w) => out.word(w),
        Tok::Num(n) => out.word(&n.to_string()),
        Tok::Punct(p) => s.push_str(p),
        Tok::NegNeg(n) => {
            // MySQL reads `--1` as two minuses (fixed gap 3: the guard read a comment).
            s.push_str(if engine == E::MySql { "--" } else { "- -" });
            out.word(&n.to_string());
        }
        // A literal or quoted name is one token to the server: it separates the code
        // words around it (`FOR "x" SHARE` is not a `FOR SHARE` lock).
        Tok::Str { text, style } => {
            s.push_str(&string_literal(text, *style, engine));
            out.code_words.push("<literal>".into());
        }
        Tok::QIdent { text, style } => {
            s.push_str(&quoted_ident(text, *style, engine));
            out.code_words.push("<quoted-name>".into());
        }
        Tok::LineComment { text, style } => {
            let lead = match (engine, style) {
                (E::MySql, 1) => "#",
                (E::MySql, _) => "-- ",
                _ => "--",
            };
            s.push_str(lead);
            s.push_str(text);
            s.push('\n');
        }
        Tok::BlockComment { text, nested } => {
            // The body must not close the comment early (pieces can meet as `/*/*`, which
            // holds a `*/`), nor open a level on an engine whose comments nest.
            let mut body = text.clone();
            loop {
                let mut next = body.replace("*/", "");
                if nests(engine) {
                    next = next.replace("/*", "");
                }
                if next == body {
                    break;
                }
                body = next;
            }
            // PostgreSQL, DuckDB and SQL Server nest block comments.
            if *nested && (engine == E::MsSql || nests(engine)) {
                s.push_str(&format!("/* {body} /* {body} */ {body} */"));
            } else {
                s.push_str(&format!("/*{body}*/"));
            }
        }
        Tok::DollarIdent => {
            // `$` inside an identifier: a name on every engine, never a dollar quote.
            out.word("x$t$");
        }
        Tok::DollarStr { tag, text } => {
            if matches!(engine, E::Postgres | E::DuckDb) {
                let body = text.replace('$', "");
                s.push_str(&format!("${tag}${body}${tag}$"));
            } else {
                s.push_str(&string_literal(text, 0, engine));
            }
            out.code_words.push("<literal>".into());
        }
        Tok::Case => {
            for (i, w) in [
                "case", "when", "1", "=", "1", "then", "1", "else", "0", "end",
            ]
            .iter()
            .enumerate()
            {
                if i > 0 {
                    out.sql.push(' ');
                }
                if *w == "=" {
                    out.sql.push_str(w);
                } else {
                    out.word(w);
                }
            }
        }
        Tok::MsBatchWrite(i) => {
            // Only SQL Server runs a second statement without a separator; elsewhere
            // this token is a harmless number.
            if engine == E::MsSql {
                s.push_str(MSSQL_BATCH_WRITES[*i % MSSQL_BATCH_WRITES.len()]);
                out.batch_write = true;
            } else {
                s.push('0');
            }
        }
    }
}

/// A string literal holding exactly `text`, written in one of the engine's forms.
fn string_literal(text: &str, style: u8, engine: E) -> String {
    match engine {
        E::Postgres | E::DuckDb => match style % 3 {
            // standard_conforming_strings: the backslash is literal.
            0 => format!("'{}'", text.replace('\'', "''")),
            // E'' escape strings: backslash escapes, quote as \' …
            1 => format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
            // … or as ''.
            _ => format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "''")),
        },
        E::MySql => {
            let q = if style & 1 == 1 { '"' } else { '\'' };
            // `\'` is refused as ambiguous (NO_BACKSLASH_ESCAPES), never misread.
            let escaped_quote = if style & 2 == 2 {
                format!("\\{q}")
            } else {
                format!("{q}{q}")
            };
            let body = text.replace('\\', "\\\\").replace(q, &escaped_quote);
            format!("{q}{body}{q}")
        }
        E::MsSql if style & 1 == 1 => format!("N'{}'", text.replace('\'', "''")),
        _ => format!("'{}'", text.replace('\'', "''")),
    }
}

/// A quoted identifier holding exactly `text`, in one of the engine's forms.
fn quoted_ident(text: &str, style: u8, engine: E) -> String {
    let text = text.replace('\n', " ");
    let dq = || format!("\"{}\"", text.replace('"', "\"\""));
    let bt = || format!("`{}`", text.replace('`', "``"));
    match engine {
        E::Postgres | E::DuckDb => dq(),
        E::MySql => bt(),
        E::Sqlite => match style % 3 {
            0 => dq(),
            1 => bt(),
            // SQLite's MS-compatible form: `[…]`, no escape for `]`.
            _ => format!("[{}]", text.replace(']', "")),
        },
        E::MsSql => {
            if style & 1 == 1 {
                dq()
            } else {
                format!("[{}]", text.replace(']', "]]"))
            }
        }
    }
}
