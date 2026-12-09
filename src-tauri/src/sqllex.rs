//! The one SQL tokenizer: where a comment, string, quoted name, dollar body or word
//! starts and ends, read with each engine's OWN lexical rules.
//!
//! Every Rust scanner that needs to tell code from not-code (the statement splitter,
//! the read-only guard's masker, the transaction classifier, the statement-shape
//! reader, the executable-comment check) asks `token` instead of carrying its own copy
//! of these rules. Copies drifted: each one disagreed with the engines somewhere, and
//! a disagreement is how a second statement or a write hides from the client while the
//! server runs it. The rules below are the engines' own scanners, and
//! `sqllex_oracle` (embedded engines) plus the driver conformance battery (server
//! engines) check them against the engines themselves.
//!
//! | rule                         | PostgreSQL / DuckDB | SQLite        | MySQL / MariaDB        | SQL Server |
//! |------------------------------|---------------------|---------------|------------------------|------------|
//! | `--` line comment            | always              | always        | only before a byte ≤ 0x20, 0x7F or the end | always |
//! | line comment ends at         | `\n` or `\r`        | `\n`          | `\n`                   | `\n` or `\r` |
//! | `#` line comment             | –                   | –             | yes                    | – |
//! | `/* */` nests                | yes                 | no            | no                     | yes |
//! | unterminated `/*`            | runs to the end     | runs to the end | runs to the end      | runs to the end |
//! | `/*! */`, `/*M! */`          | comment             | comment       | executable code        | comment |
//! | `'…'` backslash escapes      | only in `E'…'`      | no            | yes, unless `NO_BACKSLASH_ESCAPES` (ambiguous) | no |
//! | `"…"`                        | name                | name          | string, or a name under `ANSI_QUOTES` | name |
//! | `` `…` ``                    | –                   | name          | name (no escapes)      | – |
//! | `[…]`                        | –                   | name, to the first `]` | –             | name, `]]` escapes |
//! | `$tag$…$tag$`                | yes                 | –             | –                      | – |
//! | `$` inside a word            | yes                 | yes           | yes                    | yes |
//!
//! Sources: PostgreSQL `src/backend/parser/scan.l` (`newline [\n\r]`, `xcstart`
//! nesting, `xestart`, `dolqdelim`, `ident_cont` holds `$`; DuckDB vendors the same
//! scanner); SQLite `tokenize.c` (`sqlite3GetToken`: `--` to `\n`, `[` to the first
//! `]`, `IdChar` holds `$`, TCL-style `$name(…)` variables); MySQL `sql_lex.cc`
//! (`MY_LEX_COMMENT` needs `my_isspace || my_iscntrl` after `--`, backticks have no
//! escapes, `/*!` bodies are lexed as code); SQL Server's documented comment and
//! identifier rules (nested `/* */`, `[` `]]`).

use crate::script::TransactionEngine;

/// What a token is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A run of whitespace.
    Space,
    /// `-- …` (or MySQL `# …`) up to, not including, the line end.
    LineComment,
    /// `/* … */`, nested where the engine nests.
    BlockComment,
    /// MySQL/MariaDB `/*! … */` or `/*M! … */`: the server runs the body as code.
    ExecComment,
    /// A string literal (PostgreSQL `E'…'` included). On MySQL a `"…"` is one too;
    /// `quote` tells it apart.
    Str,
    /// A quoted name: `"…"`, `` `…` `` or `[…]`.
    QuotedIdent,
    /// A PostgreSQL/DuckDB `$tag$ … $tag$` body.
    Dollar,
    /// An unquoted word: keyword, name, MySQL digit-led name, SQLite/T-SQL variable.
    Word,
    /// A number (digits and what follows them up to an operator or space).
    Number,
    /// `;`
    Semi,
    /// Any other single byte.
    Punct,
}

/// One token: `b[start..end]` of the scanned text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
    /// False when a quote, comment or dollar body runs to the end of the text.
    pub closed: bool,
    /// The opening quote byte of a `Str` / `QuotedIdent` (`'`, `"`, `` ` ``, `[`).
    pub quote: u8,
    /// The engine itself reads this token two ways depending on session state, and
    /// the two readings end it at different places: a MySQL `\'` (or `\"`) is an
    /// escaped quote by default and a closing quote under `NO_BACKSLASH_ESCAPES` /
    /// `ANSI_QUOTES`, and a MySQL `/*!NNNNN … */` whose body is code on one server
    /// version and an ordinary comment on another. Execution refuses such text rather
    /// than guess.
    pub ambiguous: bool,
}

/// PostgreSQL and DuckDB share PostgreSQL's scanner.
fn pg_like(e: TransactionEngine) -> bool {
    matches!(e, TransactionEngine::Postgres | TransactionEngine::DuckDb)
}

/// Does a `--` / `#` line comment start at `b[i]`?
pub(crate) fn line_comment_at(b: &[u8], i: usize, e: TransactionEngine) -> bool {
    match b.get(i) {
        Some(b'-') if b.get(i + 1) == Some(&b'-') => {
            e != TransactionEngine::MySql || b.get(i + 2).is_none_or(|&c| c <= 0x20 || c == 0x7f)
        }
        Some(b'#') => e == TransactionEngine::MySql,
        _ => false,
    }
}

/// Does `c` end a line comment?
fn line_end(c: u8, e: TransactionEngine) -> bool {
    c == b'\n' || (c == b'\r' && (pg_like(e) || e == TransactionEngine::MsSql))
}

fn nests(e: TransactionEngine) -> bool {
    pg_like(e) || e == TransactionEngine::MsSql
}

/// Can `c` start an unquoted word?
fn word_start(c: u8, e: TransactionEngine) -> bool {
    c.is_ascii_alphabetic()
        || c == b'_'
        || c >= 0x80
        || match e {
            // MySQL names may start with a digit (`1e`, `2nd`); a pure number is read
            // the same way by everything here, so treating it as a word is harmless.
            TransactionEngine::MySql => c.is_ascii_digit() || c == b'$',
            // T-SQL variables and temp tables: `@x`, `@@ROWCOUNT`, `#t`, `##t`.
            TransactionEngine::MsSql => c == b'@' || c == b'#',
            _ => false,
        }
}

/// Can `c` continue an unquoted word?
fn word_cont(c: u8, e: TransactionEngine) -> bool {
    c.is_ascii_alphanumeric()
        || c == b'_'
        || c == b'$'
        || c >= 0x80
        || (e == TransactionEngine::MsSql && (c == b'@' || c == b'#'))
}

/// The byte index of the `$` that closes a dollar-quote TAG opening at `b[i]`
/// (`$$` or `$name$`), or `None` when this `$` opens no dollar quote (`$1` is a
/// parameter). PostgreSQL: `dolq_start [A-Za-z\200-\377_]`, `dolq_cont` adds digits.
pub(crate) fn dollar_tag_end(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    let first = *b.get(j)?;
    if first == b'$' {
        return Some(j);
    }
    if !(first.is_ascii_alphabetic() || first == b'_' || first >= 0x80) {
        return None;
    }
    j += 1;
    while let Some(&c) = b.get(j) {
        if c == b'$' {
            return Some(j);
        }
        if !(c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80) {
            return None;
        }
        j += 1;
    }
    None
}

/// The token starting at `b[i]` (`i < b.len()`), read with `e`'s rules.
pub(crate) fn token(b: &[u8], i: usize, e: TransactionEngine) -> Token {
    let n = b.len();
    let c = b[i];
    let tok = |kind, end, closed| Token {
        kind,
        start: i,
        end,
        closed,
        quote: 0,
        ambiguous: false,
    };
    if c.is_ascii_whitespace() || c == 0x0b {
        let mut j = i + 1;
        while j < n && (b[j].is_ascii_whitespace() || b[j] == 0x0b) {
            j += 1;
        }
        return tok(Kind::Space, j, true);
    }
    if line_comment_at(b, i, e) {
        let mut j = i + 1;
        while j < n && !line_end(b[j], e) {
            j += 1;
        }
        return tok(Kind::LineComment, j, true);
    }
    if c == b'/' && b.get(i + 1) == Some(&b'*') {
        if e == TransactionEngine::MySql
            && (b.get(i + 2) == Some(&b'!')
                || (matches!(b.get(i + 2), Some(b'M' | b'm')) && b.get(i + 3) == Some(&b'!')))
        {
            return exec_comment(b, i);
        }
        let (end, closed) = block_comment_end(b, i, nests(e));
        return tok(Kind::BlockComment, end, closed);
    }
    match c {
        b'\'' => return quoted(b, i, i, b'\'', Kind::Str, escapes(e), e),
        b'"' => {
            return if e == TransactionEngine::MySql {
                quoted(b, i, i, b'"', Kind::Str, Escapes::Ambiguous, e)
            } else {
                quoted(b, i, i, b'"', Kind::QuotedIdent, Escapes::None, e)
            };
        }
        b'`' if matches!(e, TransactionEngine::MySql | TransactionEngine::Sqlite) => {
            return quoted(b, i, i, b'`', Kind::QuotedIdent, Escapes::None, e);
        }
        b'[' if e == TransactionEngine::MsSql => {
            return quoted(b, i, i, b'[', Kind::QuotedIdent, Escapes::None, e);
        }
        b'[' if e == TransactionEngine::Sqlite => {
            let (end, closed) = match b[i + 1..].iter().position(|&x| x == b']') {
                Some(p) => (i + 1 + p + 1, true),
                None => (n, false),
            };
            return Token {
                quote: b'[',
                ..tok(Kind::QuotedIdent, end, closed)
            };
        }
        b'$' if pg_like(e) => {
            if let Some(close) = dollar_tag_end(b, i) {
                let tag = &b[i..=close];
                let mut j = close + 1;
                while j + tag.len() <= n {
                    if &b[j..j + tag.len()] == tag {
                        return tok(Kind::Dollar, j + tag.len(), true);
                    }
                    j += 1;
                }
                return tok(Kind::Dollar, n, false);
            }
        }
        // SQLite parameters: `$name`, `@name`, `:name`, `#name`, with TCL's `::`
        // namespace separators and one `(…)` suffix that may hold any non-space byte —
        // `;` included (`tokenize.c`, `CC_DOLLAR` / `CC_VARALPHA`).
        b'$' | b'@' | b':' | b'#' if e == TransactionEngine::Sqlite => {
            let mut j = i + 1;
            let mut named = 0usize;
            while j < n {
                let x = b[j];
                if word_cont(x, e) {
                    named += 1;
                    j += 1;
                } else if x == b'(' && named > 0 {
                    j += 1;
                    while j < n && !b[j].is_ascii_whitespace() && b[j] != b')' {
                        j += 1;
                    }
                    if j < n && b[j] == b')' {
                        j += 1;
                    }
                    break;
                } else if x == b':' && b.get(j + 1) == Some(&b':') {
                    j += 2;
                } else {
                    break;
                }
            }
            if named > 0 {
                return tok(Kind::Word, j, true);
            }
        }
        _ => {}
    }
    // PostgreSQL `E'…'`: an `e` that is a whole word, right before a quote.
    if pg_like(e) && (c == b'e' || c == b'E') && b.get(i + 1) == Some(&b'\'') {
        return quoted(b, i, i + 1, b'\'', Kind::Str, Escapes::Always, e);
    }
    if word_start(c, e) {
        let mut j = i + 1;
        while j < n && word_cont(b[j], e) {
            j += 1;
        }
        return tok(Kind::Word, j, true);
    }
    if c.is_ascii_digit() {
        let mut j = i + 1;
        while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'.') {
            j += 1;
        }
        return tok(Kind::Number, j, true);
    }
    let kind = if c == b';' { Kind::Semi } else { Kind::Punct };
    // A multi-byte character outside any word cannot occur (bytes ≥ 0x80 start one),
    // so one byte is always a whole character here.
    tok(kind, i + 1, true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Escapes {
    None,
    /// PostgreSQL `E'…'`: a backslash always escapes.
    Always,
    /// MySQL: a backslash escapes unless the session says otherwise.
    Ambiguous,
}

fn escapes(e: TransactionEngine) -> Escapes {
    if e == TransactionEngine::MySql {
        Escapes::Ambiguous
    } else {
        Escapes::None
    }
}

/// A quoted token whose opening quote is `b[open]` (`start` may be earlier: the `E`
/// of `E'…'`). The quote is doubled to escape it; `[` closes with `]`.
fn quoted(
    b: &[u8],
    start: usize,
    open: usize,
    q: u8,
    kind: Kind,
    esc: Escapes,
    _e: TransactionEngine,
) -> Token {
    let close = if q == b'[' { b']' } else { q };
    let n = b.len();
    let mut j = open + 1;
    let mut ambiguous = false;
    while j < n {
        let c = b[j];
        if esc != Escapes::None && c == b'\\' && j + 1 < n {
            if esc == Escapes::Ambiguous && b[j + 1] == close {
                ambiguous = true;
            }
            j += 2;
            continue;
        }
        if c == close {
            if b.get(j + 1) == Some(&close) {
                j += 2;
                continue;
            }
            return Token {
                kind,
                start,
                end: j + 1,
                closed: true,
                quote: q,
                ambiguous,
            };
        }
        j += 1;
    }
    Token {
        kind,
        start,
        end: n,
        closed: false,
        quote: q,
        ambiguous,
    }
}

/// `(end, closed)` of the block comment opening at `b[i..i + 2]`.
pub(crate) fn block_comment_end(b: &[u8], i: usize, nested: bool) -> (usize, bool) {
    let n = b.len();
    let mut j = i + 2;
    let mut depth = 1usize;
    while j + 1 < n {
        if b[j] == b'*' && b[j + 1] == b'/' {
            j += 2;
            depth -= 1;
            if depth == 0 {
                return (j, true);
            }
            continue;
        }
        if nested && b[j] == b'/' && b[j + 1] == b'*' {
            j += 2;
            depth += 1;
            continue;
        }
        j += 1;
    }
    (n, false)
}

/// The span of an executable comment's BODY (after `/*!`, `/*M!` and the optional
/// version digits; before the closing `*/`).
pub(crate) fn exec_body(b: &[u8], t: &Token) -> (usize, usize) {
    let mut s = t.start + 3;
    if matches!(b.get(t.start + 2), Some(b'M' | b'm')) {
        s += 1;
    }
    while s < t.end && b[s].is_ascii_digit() {
        s += 1;
    }
    let e = if t.closed { t.end - 2 } else { t.end };
    (s, e.max(s))
}

/// MySQL `/*! … */`: the server lexes the body as code (strings, names, comments)
/// and closes it at the first `*/` outside them. When its version number is above the
/// server's, the body is an ordinary comment instead, closed at the first `*/` of the
/// raw text — so the token is `ambiguous` whenever those two ends differ.
fn exec_comment(b: &[u8], i: usize) -> Token {
    let n = b.len();
    let raw_end = b[i + 2..]
        .windows(2)
        .position(|w| w == b"*/")
        .map(|p| i + 2 + p + 2);
    let mut j = i + 3;
    let mut code_end = None;
    while j < n {
        if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
            code_end = Some(j + 2);
            break;
        }
        let t = token(b, j, TransactionEngine::MySql);
        // A nested `/*!` inside the body is a plain comment to the server.
        j = if t.kind == Kind::ExecComment {
            block_comment_end(b, j, false).0
        } else {
            t.end
        };
    }
    Token {
        kind: Kind::ExecComment,
        start: i,
        end: code_end.unwrap_or(n),
        closed: code_end.is_some(),
        quote: 0,
        ambiguous: code_end != raw_end,
    }
}

/// The text inside a quoted token (`text` = its whole span), with the doubled closing
/// quote undone. An unterminated one runs to the end.
pub(crate) fn quoted_content(text: &[u8], quote: u8, closed: bool) -> String {
    let close = if quote == b'[' { b']' } else { quote };
    let end = if closed {
        text.len().saturating_sub(1)
    } else {
        text.len()
    };
    let inner = text.get(1..end.max(1)).unwrap_or_default();
    let mut out = Vec::with_capacity(inner.len());
    let mut k = 0;
    while k < inner.len() {
        out.push(inner[k]);
        k += if inner[k] == close && inner.get(k + 1) == Some(&close) {
            2
        } else {
            1
        };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Iterate the tokens of `sql` with `e`'s rules.
pub(crate) fn tokens(sql: &str, e: TransactionEngine) -> Tokens<'_> {
    Tokens {
        b: sql.as_bytes(),
        i: 0,
        e,
    }
}

pub(crate) struct Tokens<'a> {
    b: &'a [u8],
    i: usize,
    e: TransactionEngine,
}

impl Iterator for Tokens<'_> {
    type Item = Token;
    fn next(&mut self) -> Option<Token> {
        if self.i >= self.b.len() {
            return None;
        }
        let t = token(self.b, self.i, self.e);
        self.i = t.end;
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TransactionEngine as E;

    fn kinds(sql: &str, e: E) -> Vec<(Kind, &str)> {
        tokens(sql, e)
            .filter(|t| t.kind != Kind::Space)
            .map(|t| (t.kind, &sql[t.start..t.end]))
            .collect()
    }

    fn code(sql: &str, e: E) -> String {
        tokens(sql, e)
            .filter(|t| matches!(t.kind, Kind::Word | Kind::Semi))
            .filter(|t| !sql.as_bytes()[t.start].is_ascii_digit())
            .map(|t| sql[t.start..t.end].to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn each_engine_reads_its_own_comments() {
        // PostgreSQL ends `--` at a lone CR; SQLite and MySQL only at LF.
        assert_eq!(code("select 1 --x\r; drop", E::Postgres), "select ; drop");
        assert_eq!(code("select 1 --x\r; drop", E::DuckDb), "select ; drop");
        assert_eq!(code("select 1 --x\r; drop", E::Sqlite), "select");
        assert_eq!(code("select 1 -- x\r; drop", E::MySql), "select");
        // MySQL `--` needs a space or control byte after it.
        assert_eq!(code("select 1 --1 into", E::MySql), "select into");
        assert_eq!(code("select 1 -- into", E::MySql), "select");
        assert_eq!(code("select 1 --\tinto", E::MySql), "select");
        assert_eq!(code("select 1 --", E::MySql), "select");
        assert_eq!(code("select 1 # x\ninto", E::MySql), "select into");
        assert_eq!(code("select #t\ninto", E::MsSql), "select #t into");
        // Nesting.
        let nested = "select /* /* */ x */ ; drop";
        assert_eq!(code(nested, E::Postgres), "select ; drop");
        assert_eq!(code(nested, E::DuckDb), "select ; drop");
        assert_eq!(code(nested, E::MsSql), "select ; drop");
        assert_eq!(code(nested, E::Sqlite), "select x ; drop");
        assert_eq!(code(nested, E::MySql), "select x ; drop");
    }

    #[test]
    fn each_engine_reads_its_own_quotes() {
        // E'' strings: backslash escapes the quote.
        let e = r"select E'\''; drop t; --'";
        assert_eq!(code(e, E::Postgres), "select ; drop t ;");
        assert_eq!(code(e, E::DuckDb), "select ; drop t ;");
        // Plain strings take no escapes there.
        assert_eq!(code(r"select 'a\'; drop", E::Postgres), "select ; drop");
        // `somee'x'` is a word then a plain string.
        assert_eq!(
            code(r"select somee'\'; drop", E::Postgres),
            "select somee ; drop"
        );
        // MySQL: backslash escapes, and `\'` is ambiguous.
        let t = token(br"'a\'b' x", 0, E::MySql);
        assert!(t.ambiguous && t.end == 6);
        assert!(!token(br"'a\\' x", 0, E::MySql).ambiguous);
        // MySQL backticks take no escapes.
        assert_eq!(code(r"select `a\` ; drop", E::MySql), "select ; drop");
        // SQLite brackets end at the first `]`; T-SQL doubles it.
        assert_eq!(code("select [a]]; drop", E::Sqlite), "select ; drop");
        assert_eq!(code("select [a]]; x] ; drop", E::MsSql), "select ; drop");
        assert_eq!(code("select [a] ; drop", E::Postgres), "select a ; drop");
    }

    #[test]
    fn dollar_quotes_only_where_the_engine_has_them() {
        let d = "select 1 as x$t$; drop t; -- $t$";
        for e in [E::Postgres, E::DuckDb, E::Sqlite, E::MySql] {
            assert_eq!(code(d, e), "select as x$t$ ; drop t ;", "{e:?}");
        }
        let q = "select $t$; drop$t$; x";
        assert_eq!(code(q, E::Postgres), "select ; x");
        assert_eq!(code(q, E::Sqlite), "select $t$ ; drop$t$ ; x");
        assert_eq!(code(q, E::MySql), "select $t$ ; drop$t$ ; x");
        assert_eq!(code("select $é$;x$é$", E::Postgres), "select");
        assert_eq!(code("select $1; x", E::Postgres), "select ; x");
        // SQLite TCL variables may hold a `;` inside their parentheses.
        assert_eq!(code("select $a(x;y); z", E::Sqlite), "select $a(x;y) ; z");
    }

    #[test]
    fn mysql_executable_comments_are_code() {
        let k = kinds("select /*!50000 1 */, 2", E::MySql);
        assert_eq!(k[1].0, Kind::ExecComment);
        assert_eq!(k[1].1, "/*!50000 1 */");
        let t = token(b"/*! '*/' */ x", 0, E::MySql);
        assert_eq!((t.end, t.ambiguous), (11, true));
        assert_eq!(kinds("/*! x */", E::Postgres)[0].0, Kind::BlockComment);
        let b = b"/*!40101 SET x */";
        let t = token(b, 0, E::MySql);
        assert_eq!(&b[exec_body(b, &t).0..exec_body(b, &t).1], b" SET x ");
    }
}

/// `src/editor/lexer.ts` mirrors `token` for the editor. This writes the shared
/// fixture its vitest (`lexer.parity.test.ts`) replays, and fails when the checked-in
/// copy is stale: `TUSK_WRITE_LEXER_PARITY=1 cargo test --lib sqllex::parity` rewrites it.
#[cfg(test)]
mod parity {
    use super::*;
    use crate::script::TransactionEngine as E;

    const HAND: &[&str] = &[
        "select 1; select 2",
        "select 'a''b', \"c\"\"d\", `e``f`, [g]]h]",
        r"select E'\\\''; drop table t; --'",
        r"select e'\'' ; x",
        "select 1 /* a /* b */ ; */ + 2",
        "select 1 as x$t$; drop table t; -- $t$",
        "select $$a;b$$, $t$x$t$, $é$y$é$, $1, $_$z$_$",
        "select 1 --1\nfrom t # c ; x\n;",
        "select 1 -- x\r select 2; --\tz",
        r#"select '\'' ; '\\' "\"" ; `a\`"#,
        "select 1 /*!40101 , 2 */ /*M!100100 x */ /*! '*/' */ ;",
        "select [a;b] as [c]], d",
        "select :a, @b, $c, #d, $e::f(g;h) ; x",
        "select @x, #t, ##g, a@b, n$1 from [t]",
        "select 1.5e3, 2., .5, 0x1F, 1e",
        "create trigger t after insert on x begin select 1; end;",
        "select ü, 名前, a\u{0}b",
        "/* unterminated",
        "'unterminated",
        "$t$ unterminated",
        "--",
        "-",
        "\u{b}\u{c} \t\r\n;",
    ];

    const PIECES: &[&str] = &[
        "'", "''", "\"", "`", "[", "]", "$", "$t$", "$$", "$é$", "--", "-", "#", "/*", "*/", "*",
        "/", "\\", "\r", "\n", " ", ";", "e", "E'", "x", "é", ",", " as ", "(", ")", ":", "::",
        "@", "!", "1", "1.5", "/*!", "/*M!", "\t", "\u{b}",
    ];

    fn engine_name(e: E) -> &'static str {
        match e {
            E::Postgres => "postgres",
            E::DuckDb => "duckdb",
            E::Sqlite => "sqlite",
            E::MySql => "mysql",
            E::MsSql => "mssql",
        }
    }

    fn kind_name(k: Kind) -> &'static str {
        match k {
            Kind::Space => "space",
            Kind::LineComment => "line-comment",
            Kind::BlockComment => "block-comment",
            Kind::ExecComment => "exec-comment",
            Kind::Str => "string",
            Kind::QuotedIdent => "quoted",
            Kind::Dollar => "dollar",
            Kind::Word => "word",
            Kind::Number => "number",
            Kind::Semi => "semi",
            Kind::Punct => "punct",
        }
    }

    fn corpus() -> Vec<String> {
        let mut out: Vec<String> = HAND.iter().map(|s| s.to_string()).collect();
        let mut seed: u64 = 0x5eed_1e8e;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for _ in 0..60 {
            let len = 4 + next() % 14;
            out.push((0..len).map(|_| PIECES[next() % PIECES.len()]).collect());
        }
        out
    }

    fn fixture() -> String {
        let utf16 = |s: &str, byte: usize| s[..byte].encode_utf16().count();
        let mut cases = Vec::new();
        for sql in corpus() {
            for e in [E::Postgres, E::DuckDb, E::Sqlite, E::MySql, E::MsSql] {
                let toks: Vec<serde_json::Value> = tokens(&sql, e)
                    .map(|t| {
                        serde_json::json!([
                            kind_name(t.kind),
                            utf16(&sql, t.start),
                            utf16(&sql, t.end),
                            t.closed,
                            t.quote,
                            t.ambiguous
                        ])
                    })
                    .collect();
                cases.push(
                    serde_json::json!({ "engine": engine_name(e), "sql": sql, "tokens": toks }),
                );
            }
        }
        let mut text = String::from("[\n");
        for (k, c) in cases.iter().enumerate() {
            text.push_str(&c.to_string());
            text.push_str(if k + 1 < cases.len() { ",\n" } else { "\n" });
        }
        text.push_str("]\n");
        text
    }

    #[test]
    fn fixture_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/editor/lexer.parity.json");
        let want = fixture();
        if std::env::var("TUSK_WRITE_LEXER_PARITY").is_ok_and(|v| v == "1") {
            std::fs::write(&path, &want).unwrap();
        }
        let have = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        assert!(
            have == want,
            "src/editor/lexer.parity.json is stale: run TUSK_WRITE_LEXER_PARITY=1 cargo test --lib sqllex::parity"
        );
    }
}
