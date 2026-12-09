//! Local diagnostics log: what Tusk did and how long each part took.
//!
//! One JSON object per line under `<app-config>/logs/tusk.log`, rotated to
//! `tusk.1.log` at [`MAX_LOG_BYTES`], so at most two files exist. Nothing is ever
//! transmitted; the user reads it or sends a report (Settings → Diagnostics).
//!
//! **What may be logged:** durations, counts, sizes, engine names, server version
//! strings, booleans and fixed words. **What may not:** SQL text, identifiers,
//! result values, error messages (database errors quote row data), host names,
//! user names, database names and file paths. A statement is described by a
//! keyword from a fixed list and its length, nothing else. Events from the
//! frontend pass through [`sanitize`], which keeps only short plain values.
//!
//! Writing happens on one background thread behind a bounded channel: a slow disk
//! or a virus scanner can drop log lines but can never stall a query.

use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// How much of the log a report carries (the newest part).
pub const MAX_REPORT_LOG_BYTES: usize = 512 * 1024;
const QUEUE_LINES: usize = 2048;
const MAX_LINE_BYTES: usize = 4096;
const LOG_NAME: &str = "tusk.log";
const OLD_LOG_NAME: &str = "tusk.1.log";

struct Logger {
    dir: PathBuf,
    tx: SyncSender<String>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

/// Start the log in `dir` (created on first write). Called once at startup; until
/// then, and in tests, [`event`] is a no-op.
pub fn init(dir: PathBuf) {
    let (tx, rx) = sync_channel::<String>(QUEUE_LINES);
    let writer_dir = dir.clone();
    let spawned = std::thread::Builder::new()
        .name("tusk-diag".into())
        .spawn(move || {
            let mut file = LogFile::new(writer_dir);
            for line in rx {
                file.append(&line);
            }
        });
    if spawned.is_ok() {
        let _ = LOGGER.set(Logger { dir, tx });
    }
}

/// Where the current log file lives, once the log is running.
pub fn log_path() -> Option<PathBuf> {
    LOGGER.get().map(|logger| logger.dir.join(LOG_NAME))
}

/// The append-and-rotate file. Owned by the writer thread; every failure is
/// swallowed, because diagnostics must never become the thing that breaks.
struct LogFile {
    dir: PathBuf,
    file: Option<std::fs::File>,
    size: u64,
}

impl LogFile {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            file: None,
            size: 0,
        }
    }

    fn open(&mut self) -> Option<&mut std::fs::File> {
        if self.file.is_none() {
            std::fs::create_dir_all(&self.dir).ok()?;
            let path = self.dir.join(LOG_NAME);
            // Never follow a link someone left where the log should be.
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
                return None;
            }
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options.open(&path).ok()?;
            self.size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
            self.file = Some(file);
        }
        self.file.as_mut()
    }

    fn append(&mut self, line: &str) {
        if self.size + line.len() as u64 + 1 > MAX_LOG_BYTES && self.size > 0 {
            self.file = None;
            let _ = std::fs::rename(self.dir.join(LOG_NAME), self.dir.join(OLD_LOG_NAME));
            self.size = 0;
        }
        let Some(file) = self.open() else { return };
        if file
            .write_all(line.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .is_ok()
        {
            self.size += line.len() as u64 + 1;
        } else {
            self.file = None;
        }
    }
}

/// `2026-12-09T14:03:27.512Z` for a Unix time in milliseconds (proleptic Gregorian,
/// the days-to-civil algorithm; chrono's clock feature is not compiled in).
fn iso_utc(ms: u128) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

pub fn now_iso() -> String {
    iso_utc(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
    )
}

fn render(kind: &str, fields: Map<String, Value>) -> String {
    let mut line = Map::with_capacity(fields.len() + 2);
    line.insert("ts".into(), Value::String(now_iso()));
    line.insert("kind".into(), Value::String(kind.to_string()));
    for (key, value) in fields {
        if key != "ts" && key != "kind" {
            line.insert(key, value);
        }
    }
    let mut text = Value::Object(line).to_string();
    if text.len() > MAX_LINE_BYTES {
        text = serde_json::json!({ "ts": now_iso(), "kind": kind, "dropped": "line too long" })
            .to_string();
    }
    text
}

/// Record one event. Cheap and non-blocking; a full queue drops the line.
pub fn event(kind: &str, fields: Map<String, Value>) {
    let Some(logger) = LOGGER.get() else { return };
    match logger.tx.try_send(render(kind, fields)) {
        Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Milliseconds with one decimal: sub-millisecond phases still show up.
pub fn ms(duration: Duration) -> Value {
    let tenths = (duration.as_secs_f64() * 10_000.0).round() / 10.0;
    serde_json::Number::from_f64(tenths).map_or(Value::Null, Value::Number)
}

/// A timed command: `lap("lock")` records `lock_ms` since the previous lap, and
/// `finish` adds `total_ms` and the outcome, then writes the event.
pub struct Span {
    kind: &'static str,
    start: Instant,
    last: Instant,
    fields: Map<String, Value>,
}

impl Span {
    pub fn start(kind: &'static str, connection_id: &str) -> Self {
        let now = Instant::now();
        let mut fields = Map::new();
        if !connection_id.is_empty() {
            fields.insert("conn".into(), Value::String(short(connection_id, 64)));
        }
        Self {
            kind,
            start: now,
            last: now,
            fields,
        }
    }

    pub fn lap(&mut self, name: &str) {
        let now = Instant::now();
        self.fields
            .insert(format!("{name}_ms"), ms(now.duration_since(self.last)));
        self.last = now;
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.fields.insert(key.to_string(), value.into());
    }

    pub fn finish(mut self, ok: bool) {
        self.fields
            .insert("total_ms".into(), ms(self.start.elapsed()));
        self.fields.insert("ok".into(), Value::Bool(ok));
        event(self.kind, self.fields);
    }
}

fn short(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// The leading keyword of a statement IF it is one of these, else `OTHER`. A
/// fixed list, so nothing the user typed can reach the log through it.
pub fn statement_kind(first_word: &str) -> &'static str {
    const KINDS: &[&str] = &[
        "SELECT",
        "WITH",
        "VALUES",
        "TABLE",
        "FROM",
        "INSERT",
        "UPDATE",
        "DELETE",
        "MERGE",
        "REPLACE",
        "CREATE",
        "ALTER",
        "DROP",
        "TRUNCATE",
        "COMMENT",
        "GRANT",
        "REVOKE",
        "EXPLAIN",
        "ANALYZE",
        "VACUUM",
        "REINDEX",
        "CLUSTER",
        "REFRESH",
        "SHOW",
        "DESCRIBE",
        "DESC",
        "SET",
        "RESET",
        "USE",
        "PRAGMA",
        "CALL",
        "EXEC",
        "EXECUTE",
        "DO",
        "COPY",
        "BEGIN",
        "START",
        "COMMIT",
        "END",
        "ROLLBACK",
        "ABORT",
        "SAVEPOINT",
        "RELEASE",
        "SAVE",
        "LOCK",
        "PREPARE",
        "DEALLOCATE",
        "DECLARE",
        "FETCH",
        "CLOSE",
        "ATTACH",
        "DETACH",
        "INSTALL",
        "LOAD",
        "PIVOT",
        "UNPIVOT",
        "SUMMARIZE",
        "CHECKPOINT",
        "IF",
        "PRINT",
        "WAITFOR",
        "KILL",
        "OPTIMIZE",
        "FLUSH",
        "HANDLER",
        "RENAME",
        "IMPORT",
        "EXPORT",
        "LISTEN",
        "NOTIFY",
        "UNLISTEN",
        "DISCARD",
        "SECURITY",
    ];
    KINDS
        .iter()
        .find(|kind| kind.eq_ignore_ascii_case(first_word))
        .copied()
        .unwrap_or("OTHER")
}

const MAX_UI_FIELDS: usize = 24;
const MAX_UI_STRING: usize = 120;

fn plain_name(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Bound an event sent by the frontend: a plain kind (logged as `ui.<kind>`), at
/// most 24 plain-named fields, and only numbers, booleans, null and short strings
/// without control characters as values. Anything else is dropped, not repaired.
pub fn sanitize(kind: &str, fields: &Map<String, Value>) -> Option<(String, Map<String, Value>)> {
    if !plain_name(kind, 40) {
        return None;
    }
    let mut clean = Map::new();
    for (key, value) in fields {
        if clean.len() >= MAX_UI_FIELDS {
            break;
        }
        if !plain_name(key, 32) {
            continue;
        }
        let value = match value {
            Value::Null | Value::Bool(_) => value.clone(),
            Value::Number(n) if n.as_f64().is_some_and(f64::is_finite) => value.clone(),
            Value::String(s) => Value::String(short(s, MAX_UI_STRING)),
            _ => continue,
        };
        clean.insert(key.clone(), value);
    }
    Some((format!("ui.{kind}"), clean))
}

/// The newest `max` bytes of the log across both files, cut at a line start.
fn recent_from(dir: &Path, max: usize) -> String {
    let mut bytes = Vec::new();
    for name in [OLD_LOG_NAME, LOG_NAME] {
        let path = dir.join(name);
        if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        if let Ok(file) = std::fs::File::open(&path) {
            use std::io::Read;
            // Each file is capped at MAX_LOG_BYTES by rotation; bound the read anyway.
            let _ = file.take(MAX_LOG_BYTES * 2).read_to_end(&mut bytes);
        }
    }
    let mut start = bytes.len().saturating_sub(max);
    if start > 0 {
        start = bytes[start..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |at| start + at + 1);
    }
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

/// The newest part of the log, for a report. Empty before `init`.
pub fn recent(max: usize) -> String {
    LOGGER
        .get()
        .map(|logger| recent_from(&logger.dir, max))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_iso_utc() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso_utc(1_796_826_607_512), "2026-12-09T14:30:07.512Z");
        assert_eq!(iso_utc(1_709_251_199_999), "2024-02-29T23:59:59.999Z");
    }

    #[test]
    fn statement_kind_is_a_fixed_vocabulary() {
        assert_eq!(statement_kind("select"), "SELECT");
        assert_eq!(statement_kind("With"), "WITH");
        assert_eq!(statement_kind("hunter2"), "OTHER");
        assert_eq!(statement_kind(""), "OTHER");
    }

    #[test]
    fn frontend_events_keep_only_short_plain_values() {
        let fields: Map<String, Value> = serde_json::from_str(
            r#"{"total_ms": 12.5, "ok": true, "label": "run", "sql": {"text": "SELECT 1"},
                "list": [1], "bad key": 1, "note": "a\nb", "none": null}"#,
        )
        .unwrap();
        let (kind, clean) = sanitize("op", &fields).unwrap();
        assert_eq!(kind, "ui.op");
        assert_eq!(clean.len(), 5, "{clean:?}");
        assert_eq!(clean["note"], "ab");
        assert!(!clean.contains_key("sql") && !clean.contains_key("list"));
        assert!(sanitize("bad kind", &fields).is_none());
        assert!(sanitize("", &fields).is_none());

        let long: Map<String, Value> =
            serde_json::from_str(&format!(r#"{{"s": "{}"}}"#, "x".repeat(500))).unwrap();
        assert_eq!(
            sanitize("op", &long).unwrap().1["s"]
                .as_str()
                .unwrap()
                .len(),
            120
        );
        let many: Map<String, Value> = (0..100)
            .map(|i| (format!("k{i}"), Value::from(i)))
            .collect();
        assert_eq!(sanitize("op", &many).unwrap().1.len(), MAX_UI_FIELDS);
    }

    #[test]
    fn log_rotates_and_recent_reads_the_newest_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = LogFile::new(dir.path().join("logs"));
        let line = "x".repeat(1023);
        // 1 KiB per line: 1,500 lines cross the 1 MiB cap once.
        for _ in 0..1500 {
            file.append(&line);
        }
        file.append("last");
        let logs = dir.path().join("logs");
        let old = std::fs::metadata(logs.join(OLD_LOG_NAME)).unwrap().len();
        let new = std::fs::metadata(logs.join(LOG_NAME)).unwrap().len();
        assert!(old <= MAX_LOG_BYTES && new <= MAX_LOG_BYTES, "{old} {new}");
        assert_eq!(old + new, 1500 * 1024 + 5);

        let tail = recent_from(&logs, 3000);
        assert!(tail.ends_with("last\n"));
        // Cut at a line start: whole lines only.
        assert!(
            tail.lines().all(|l| l == "last" || l.len() == 1023),
            "{}",
            tail.len()
        );
        assert!(tail.len() <= 3000);
        assert_eq!(recent_from(&dir.path().join("missing"), 3000), "");
    }

    #[test]
    fn rendered_lines_carry_time_kind_and_fields() {
        let mut span = Span::start("run_query", "c1");
        span.lap("lock");
        span.set("rows", 3);
        let line = render(span.kind, span.fields.clone());
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["kind"], "run_query");
        assert_eq!(parsed["conn"], "c1");
        assert_eq!(parsed["rows"], 3);
        assert!(parsed["lock_ms"].is_number());
        assert!(parsed["ts"].as_str().unwrap().ends_with('Z'));
    }
}
