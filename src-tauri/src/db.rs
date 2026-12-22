use serde::{Deserialize, Serialize};
use tokio_postgres::config::SslMode;
use tokio_postgres::{Client, SimpleQueryMessage};

/// An SSH host key the user has never trusted, attached to the connect failure so the
/// frontend can show the fingerprint and offer Trust / Cancel. Only the *unknown* case
/// carries this payload: a host key that CHANGED is a plain error with no prompt,
/// because there is no safe one-click answer to it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshHostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
}

/// Error type returned to the frontend. Transaction-aware commands attach the
/// authoritative state observed after the failure.
#[derive(Debug, Serialize)]
pub struct AppError {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction: Option<TransactionStatus>,
    #[serde(rename = "sshHostKey", skip_serializing_if = "Option::is_none")]
    /// Boxed so `AppError` stays small: it is the `Err` half of nearly every function
    /// in this crate, and an inline prompt would push every `Result` past clippy's
    /// large-error threshold.
    pub ssh_host_key: Option<Box<SshHostKeyPrompt>>,
    /// Whether the operation stopped because the user cancelled it, where the code that
    /// produced the error KNOWS: `Some(true)` for a cancellation (PostgreSQL's
    /// `query_canceled`, a DuckDB interrupt, a cooperative stop), `Some(false)` for an
    /// engine error that is definitely not one. `None` (sent as no field) leaves the
    /// frontend to its message test, which is all an error wrapped by `format!` keeps;
    /// a definite answer matters because a message can say "cancel" for any reason —
    /// a table named `cancellations` in a binder error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
}

impl AppError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            transaction: None,
            ssh_host_key: None,
            cancelled: None,
        }
    }

    /// An error for an operation the user cancelled.
    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            cancelled: Some(true),
            ..Self::new(msg)
        }
    }

    /// Record what the producer knows about whether this was a cancellation.
    pub fn with_cancelled(mut self, cancelled: bool) -> Self {
        self.cancelled = Some(cancelled);
        self
    }

    pub fn with_transaction(mut self, transaction: TransactionStatus) -> Self {
        self.transaction = Some(transaction);
        self
    }

    pub fn with_ssh_host_key(mut self, prompt: SshHostKeyPrompt) -> Self {
        self.ssh_host_key = Some(Box::new(prompt));
        self
    }
}

impl From<tokio_postgres::Error> for AppError {
    fn from(e: tokio_postgres::Error) -> Self {
        use std::error::Error;
        // tokio-postgres' top-level Display is often just "db error" / "error
        // connecting to server" — the useful detail lives in the DbError or the
        // source chain. Surface that instead.
        let message = if let Some(db) = e.as_db_error() {
            match db.hint() {
                Some(h) => format!("{} (hint: {h})", db.message()),
                None => db.message().to_string(),
            }
        } else if let Some(src) = e.source() {
            format!("{e}: {src}")
        } else {
            e.to_string()
        };
        // A cancel the user asked for reaches the session as `query_canceled`; any
        // other server error is definitely not one, whatever its text says.
        let cancelled = e
            .code()
            .map(|code| *code == tokio_postgres::error::SqlState::QUERY_CANCELED);
        Self {
            message,
            transaction: None,
            ssh_host_key: None,
            cancelled,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConnectionConfig {
    /// "postgres" (default) | "duckdb" | … — selects the driver. Network fields below
    /// are ignored by embedded drivers (DuckDB uses `path`).
    #[serde(default)]
    pub driver: Option<String>,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub dbname: String,
    /// "disable" | "prefer" (default) | "require" | "verify-full".
    #[serde(default)]
    pub sslmode: Option<String>,
    /// When true, the session is set read-only (writes/DDL rejected by the server).
    #[serde(default)]
    pub read_only: bool,
    /// Embedded-driver database file (DuckDB/SQLite): an absolute path or ":memory:".
    #[serde(default)]
    pub path: Option<String>,
    /// Optional SSH tunnel. `host`/`port` above stay the DATABASE endpoint as reached
    /// from the SSH server; the driver dials a loopback port instead (see `ssh.rs`).
    /// Network drivers only.
    #[serde(default)]
    pub ssh: Option<crate::ssh::SshConfig>,
    /// How the session signs in. Absent or "password" = the driver's own login with
    /// `user`/`password`. "windows" (SQL Server only) = Windows authentication as the
    /// account running Tusk: the operating system proves the identity through SSPI, so
    /// `user` and `password` must be empty and nothing is stored in the keychain.
    #[serde(default)]
    pub auth: Option<String>,
}

/// `ConnectionConfig.auth` for Windows authentication (SQL Server's "trusted
/// connection"). Mirrored by `WINDOWS_AUTH` in `src/connections.ts`.
pub const WINDOWS_AUTH: &str = "windows";

impl ConnectionConfig {
    pub fn validate(&self) -> Result<(), AppError> {
        let driver = self.driver.as_deref().unwrap_or("postgres");
        if !matches!(driver, "postgres" | "duckdb" | "sqlite" | "mysql" | "mssql") {
            return Err(AppError::new(format!("unknown driver: {driver}")));
        }
        match self.auth.as_deref() {
            None | Some("password") => {}
            Some(WINDOWS_AUTH) => {
                if driver != "mssql" {
                    return Err(AppError::new(
                        "Windows authentication is only available for SQL Server",
                    ));
                }
                // The session is the Windows account running Tusk. A user name here
                // would be ignored, and the connection would look like it belonged to
                // someone it does not.
                if !self.user.is_empty() || !self.password.is_empty() {
                    return Err(AppError::new(
                        "Windows authentication signs in as the current Windows account: leave the user and password empty",
                    ));
                }
            }
            Some(other) => {
                return Err(AppError::new(format!(
                    "unknown authentication method: {other}"
                )));
            }
        }
        if matches!(driver, "postgres" | "mysql" | "mssql") {
            if let Some(ssh) = &self.ssh {
                ssh.validate()?;
            }
            if self.port == 0 {
                return Err(AppError::new("port must be between 1 and 65535"));
            }
            if self.host.len() > 1_000
                || self.user.len() > 1_000
                || self.dbname.len() > 1_000
                || self.password.len() > 64 * 1024
            {
                return Err(AppError::new("connection field exceeds its size limit"));
            }
            let ssl = self.sslmode.as_deref().unwrap_or("prefer");
            if !matches!(
                ssl,
                "disable" | "prefer" | "require" | "verify-ca" | "verify-full"
            ) {
                return Err(AppError::new(format!("unknown sslmode: {ssl}")));
            }
        } else {
            if self.ssh.is_some() {
                return Err(AppError::new(
                    "SSH tunnelling is only available for network drivers (PostgreSQL, MySQL, SQL Server)",
                ));
            }
            if self.path.as_ref().is_some_and(|p| p.len() > 32_768) {
                return Err(AppError::new("database path is too long"));
            }
        }
        Ok(())
    }

    /// True when this connection reaches the database through an SSH tunnel.
    pub fn tunnelled(&self) -> bool {
        self.ssh.is_some()
    }

    /// True when the session signs in with Windows authentication (see `auth`).
    pub fn windows_auth(&self) -> bool {
        self.auth.as_deref() == Some(WINDOWS_AUTH)
    }
}

#[derive(Debug, Serialize)]
pub struct ConnectResult {
    pub connection_id: String,
    pub server_version: String,
    pub read_only: bool,
    /// The session reaches the database through an SSH tunnel — surfaced next to the
    /// connection target so the displayed host is never mistaken for a direct route.
    #[serde(rename = "viaSsh")]
    pub via_ssh: bool,
}

/// Result of a query: either a page of rows (reads) or a status message (writes/DDL).
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueryOutcome {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        done: bool,
        /// Optional advisory context for the result status line.
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Exec {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionState {
    Idle,
    Configured,
    Active,
    Failed,
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionMode {
    None,
    Explicit,
    AutocommitOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionHealth {
    Healthy,
    RecoveryRequired,
    Lost,
}

/// Authoritative manual-transaction state for one registered connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionStatus {
    pub state: TransactionState,
    pub revision: u64,
    pub id: Option<String>,
    pub owner: Option<String>,
    pub mode: TransactionMode,
    pub health: TransactionHealth,
}

impl Default for TransactionStatus {
    fn default() -> Self {
        Self {
            state: TransactionState::Idle,
            revision: 0,
            id: None,
            owner: None,
            mode: TransactionMode::None,
            health: TransactionHealth::Healthy,
        }
    }
}

impl TransactionStatus {
    pub fn owns_session(&self) -> bool {
        self.state != TransactionState::Idle
    }
}

/// `run_query` success payload. Flattening preserves the existing outcome fields while
/// adding transaction state beside them.
#[derive(Debug, Serialize)]
pub struct QueryResult {
    #[serde(flatten)]
    pub outcome: QueryOutcome,
    pub transaction: TransactionStatus,
}

/// Internal page returned by drivers.
#[derive(Debug, Serialize)]
pub struct FetchResult {
    pub rows: Vec<Vec<Option<String>>>,
    pub done: bool,
}

/// `fetch_more` success payload.
#[derive(Debug, Serialize)]
pub struct FetchResponse {
    pub rows: Vec<Vec<Option<String>>>,
    pub done: bool,
    /// The stream still had an owner but its server-side cursor was already closed by an
    /// intervening command (metadata read, sidebar DDL, export, import). The rows loaded
    /// so far are all the UI will ever get from this result; it must be marked
    /// incomplete rather than silently reported as complete.
    pub interrupted: bool,
    pub transaction: TransactionStatus,
}

/// Open a Postgres connection (TLS per sslmode) and return the client + server version.
/// Map an sslmode string to a `SslMode` (encrypt) flag.
fn ssl_mode_of(cfg: &ConnectionConfig) -> Result<SslMode, AppError> {
    match cfg.sslmode.as_deref().unwrap_or("prefer") {
        "disable" => Ok(SslMode::Disable),
        "prefer" => Ok(SslMode::Prefer),
        "require" | "verify-ca" | "verify-full" => Ok(SslMode::Require),
        other => Err(AppError::new(format!("unknown sslmode: {other}"))),
    }
}

/// Build a TLS connector matching the connection's sslmode: always encrypt, but verify
/// the certificate only for `verify-ca`/`verify-full` (libpq semantics). Reused by
/// `open` and by the query-cancel path (which opens its own short-lived connection).
pub fn make_tls(cfg: &ConnectionConfig) -> Result<postgres_native_tls::MakeTlsConnector, AppError> {
    let strict = matches!(
        cfg.sslmode.as_deref(),
        Some("verify-ca") | Some("verify-full")
    );
    let mut builder = native_tls::TlsConnector::builder();
    if !strict {
        builder.danger_accept_invalid_certs(true);
        builder.danger_accept_invalid_hostnames(true);
    }
    let connector = builder.build().map_err(|e| AppError::new(e.to_string()))?;
    Ok(postgres_native_tls::MakeTlsConnector::new(connector))
}

/// Open a PostgreSQL connection, optionally validating TLS against a different name
/// than the address dialled.
///
/// `tls_host` exists for the SSH tunnel: the socket goes to `127.0.0.1:<tunnel port>`
/// while the TLS peer is still the real server, so `sslmode=verify-full` has to check
/// the certificate against the configured hostname or it fails every time.
/// tokio-postgres splits exactly this way — `host` is the name used for TLS
/// validation, `hostaddr` is the address actually dialled.
pub async fn open_with_tls_host(
    cfg: &ConnectionConfig,
    tls_host: Option<&str>,
) -> Result<(Client, String), AppError> {
    let ssl_mode = ssl_mode_of(cfg)?;
    let tls = make_tls(cfg)?;

    let mut pgcfg = tokio_postgres::Config::new();
    match tls_host.filter(|name| !name.is_empty()) {
        Some(name) => {
            let addr: std::net::IpAddr = cfg.host.parse().map_err(|_| {
                AppError::new(format!(
                    "the tunnelled dial address `{}` is not a numeric IP",
                    cfg.host
                ))
            })?;
            pgcfg.host(name).hostaddr(addr);
        }
        None => {
            pgcfg.host(&cfg.host);
        }
    }
    pgcfg
        .port(cfg.port)
        .user(&cfg.user)
        .password(&cfg.password)
        .dbname(&cfg.dbname)
        .ssl_mode(ssl_mode)
        // Fail fast on a real network/host problem without ever capping query
        // duration: a 10s connect timeout bounds the open path, and aggressive TCP
        // keepalives (+ user-timeout) drop a *dead* connection in ~10-15s — while a
        // slow-but-alive query keeps getting ACKs and runs as long as it needs.
        .connect_timeout(std::time::Duration::from_secs(10))
        .tcp_user_timeout(std::time::Duration::from_secs(15))
        .keepalives(true)
        .keepalives_idle(std::time::Duration::from_secs(5))
        .keepalives_interval(std::time::Duration::from_secs(2))
        .keepalives_retries(3);

    let (client, connection) = pgcfg.connect(tls).await?;

    // Drive the connection's I/O in the background on Tauri's async runtime.
    tauri::async_runtime::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("[tusk] postgres connection error: {e}");
        }
    });

    if cfg.read_only {
        client
            .batch_execute("SET default_transaction_read_only = on")
            .await?;
    }

    let server_version = client
        .simple_query("SHOW server_version")
        .await?
        .into_iter()
        .find_map(|m| match m {
            SimpleQueryMessage::Row(r) => r.try_get(0).ok().flatten().map(|s| s.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| "unknown".to_string());

    Ok((client, server_version))
}

pub type TextResult = (Vec<String>, Vec<Vec<Option<String>>>);

#[derive(Clone, Copy)]
pub(crate) struct TextLimits {
    pub max_rows: usize,
    pub max_columns: usize,
    pub max_cells: usize,
    pub max_cell_bytes: usize,
    pub max_total_bytes: usize,
}

/// Limits for query pages: what a driver collects from the server per page, and the
/// same shape re-checked before the page crosses the Tauri IPC boundary. Every other
/// table below is a stated deviation from this one, never a second set of numbers.
pub(crate) const USER_TEXT_LIMITS: TextLimits = TextLimits {
    max_rows: 50_000,
    max_columns: 10_000,
    max_cells: 2_000_000,
    max_cell_bytes: 1024 * 1024,
    max_total_bytes: 64 * 1024 * 1024,
};

/// Rows the frontend sends INTO the backend (loaded-row export, clipboard parity):
/// a tab can accumulate more than one page, so only the row count is wider.
pub(crate) const IPC_PAYLOAD_LIMITS: TextLimits = TextLimits {
    max_rows: 200_000,
    ..USER_TEXT_LIMITS
};

/// Limits for catalog output. DDL reconstruction opts into a larger per-cell limit
/// below, but ordinary metadata should never need multi-megabyte scalar values.
pub(crate) const CATALOG_TEXT_LIMITS: TextLimits = TextLimits {
    max_rows: 100_000,
    ..USER_TEXT_LIMITS
};

/// The database monitor's own fixed statements (`monitor/pg.rs`): one row per fast
/// tick and a process list of at most 500 rows every activity tick. The widest cell
/// is the fast tier's state × wait histogram as JSON (a few dozen buckets); query
/// text is cut to 1,024 characters in SQL, so a row stays a few KiB even when the
/// server's `track_activity_query_size` is raised.
pub(crate) const MONITOR_TEXT_LIMITS: TextLimits = TextLimits {
    max_rows: 500,
    max_cell_bytes: 16 * 1024,
    max_total_bytes: 4 * 1024 * 1024,
    ..CATALOG_TEXT_LIMITS
};

/// The monitor's `pg_stat_statements` read: one numbers-only row per tracked
/// statement (no query text), so more rows than any other monitor list, each tiny.
pub(crate) const MONITOR_STATEMENT_LIMITS: TextLimits = TextLimits {
    max_rows: 10_000,
    max_cell_bytes: 1024,
    max_total_bytes: 8 * 1024 * 1024,
    ..MONITOR_TEXT_LIMITS
};

pub(crate) const DDL_TEXT_LIMITS: TextLimits = TextLimits {
    max_rows: 100_000,
    max_cell_bytes: 8 * 1024 * 1024,
    max_total_bytes: 32 * 1024 * 1024,
    ..USER_TEXT_LIMITS
};

pub(crate) struct TextBudget {
    limits: TextLimits,
    columns: usize,
    rows: usize,
    cells: usize,
    bytes: usize,
    /// Charge container overhead per row and cell as well as text bytes: the budget
    /// then bounds the MEMORY a retained result occupies, not only its text.
    overhead: bool,
}

impl TextBudget {
    pub(crate) fn new(columns: &[String], limits: TextLimits) -> Result<Self, AppError> {
        Self::build(columns, limits, false)
    }

    /// A budget for a result that is held in memory rather than streamed to a sink.
    pub(crate) fn with_overhead(columns: &[String], limits: TextLimits) -> Result<Self, AppError> {
        Self::build(columns, limits, true)
    }

    fn build(columns: &[String], limits: TextLimits, overhead: bool) -> Result<Self, AppError> {
        if columns.len() > limits.max_columns {
            return Err(AppError::new("database result has too many columns"));
        }
        let mut budget = Self {
            limits,
            columns: columns.len(),
            rows: 0,
            cells: 0,
            bytes: 0,
            overhead,
        };
        if overhead {
            budget.bytes = columns.len().saturating_mul(std::mem::size_of::<String>());
        }
        for column in columns {
            budget.add_value(column, "column name")?;
        }
        Ok(budget)
    }

    /// Check one complete page against `limits` in one call.
    pub(crate) fn check(
        columns: &[String],
        rows: &[Vec<Option<String>>],
        limits: TextLimits,
    ) -> Result<(), AppError> {
        let mut budget = Self::new(columns, limits)?;
        for row in rows {
            budget.add_row(row)?;
        }
        Ok(())
    }

    /// Check a page whose column names are not at hand (a fetched continuation page):
    /// the width is the first row's, and every row must match it.
    pub(crate) fn check_rows(
        rows: &[Vec<Option<String>>],
        limits: TextLimits,
    ) -> Result<(), AppError> {
        let width = rows.first().map_or(0, Vec::len);
        Self::check(&vec![String::new(); width], rows, limits)
    }

    fn add_value(&mut self, value: &str, label: &str) -> Result<(), AppError> {
        if value.len() > self.limits.max_cell_bytes {
            return Err(AppError::new(format!(
                "database result {label} exceeds the {}-byte limit",
                self.limits.max_cell_bytes
            )));
        }
        self.bytes = self.bytes.saturating_add(value.len());
        if self.bytes > self.limits.max_total_bytes {
            return Err(AppError::new(format!(
                "database result exceeds the {}-byte limit",
                self.limits.max_total_bytes
            )));
        }
        Ok(())
    }

    pub(crate) fn add_row(&mut self, row: &[Option<String>]) -> Result<(), AppError> {
        if row.len() != self.columns {
            return Err(AppError::new("database returned an inconsistent row shape"));
        }
        self.rows = self.rows.saturating_add(1);
        self.cells = self.cells.saturating_add(row.len());
        if self.rows > self.limits.max_rows || self.cells > self.limits.max_cells {
            return Err(AppError::new(
                "database result exceeds its row or cell limit",
            ));
        }
        if self.overhead {
            self.bytes = self
                .bytes
                .saturating_add(std::mem::size_of::<Vec<Option<String>>>())
                .saturating_add(
                    row.len()
                        .saturating_mul(std::mem::size_of::<Option<String>>()),
                );
            if self.bytes > self.limits.max_total_bytes {
                return Err(AppError::new(format!(
                    "database result exceeds the {}-byte limit",
                    self.limits.max_total_bytes
                )));
            }
        }
        for value in row.iter().flatten() {
            self.add_value(value, "value")?;
        }
        Ok(())
    }
}

/// Extract one result set as text. Invalid server-encoding text is a typed failure:
/// `SimpleQueryRow` doesn't expose the original bytes, so replacement characters could
/// not be reversed. Binary types represented by valid text (for example PostgreSQL
/// bytea's `\x...`) pass through unchanged.
pub fn collect_rows(messages: &[SimpleQueryMessage]) -> Result<TextResult, AppError> {
    collect_rows_limited(messages, CATALOG_TEXT_LIMITS)
}

pub(crate) fn collect_rows_limited(
    messages: &[SimpleQueryMessage],
    limits: TextLimits,
) -> Result<TextResult, AppError> {
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut budget: Option<TextBudget> = None;
    for m in messages {
        match m {
            // Sent before the data rows — so a zero-row result still reports its column
            // names (an empty SELECT shows its headers instead of "no results").
            SimpleQueryMessage::RowDescription(cols) => {
                if columns.is_empty() {
                    columns = cols.iter().map(|c| c.name().to_string()).collect();
                    budget = Some(TextBudget::new(&columns, limits)?);
                } else {
                    return Err(AppError::new(
                        "database returned multiple result sets where one was expected",
                    ));
                }
            }
            SimpleQueryMessage::Row(r) => {
                let cols = r.columns();
                if columns.is_empty() {
                    columns = cols.iter().map(|c| c.name().to_string()).collect();
                    budget = Some(TextBudget::new(&columns, limits)?);
                }
                let mut row = Vec::with_capacity(cols.len());
                for i in 0..cols.len() {
                    // try_get, never get: `get` PANICS when the value isn't valid
                    // UTF-8, which is reachable with zero malice — an SQL_ASCII
                    // database holding latin1 bytes fails here on every SELECT.
                    row.push(match r.try_get(i) {
                        Ok(v) => v.map(|s| s.to_string()),
                        Err(error) => {
                            return Err(AppError::new(format!(
                                "query result column {} contains invalid UTF-8: {error}",
                                i + 1
                            )))
                        }
                    });
                }
                if budget.is_none() {
                    budget = Some(TextBudget::new(&columns, limits)?);
                }
                budget
                    .as_mut()
                    .expect("row columns initialize the text budget")
                    .add_row(&row)?;
                rows.push(row);
            }
            _ => {}
        }
    }
    Ok((columns, rows))
}

/// Quote a Postgres identifier.
pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Quote a PostgreSQL text literal independently of the session's
/// `standard_conforming_strings` setting. Escape-string syntax gives backslashes
/// one defined meaning; doubling both backslashes and quotes preserves the input.
pub fn pg_string_literal(value: &str) -> Result<String, AppError> {
    if value.contains('\0') {
        return Err(AppError::new(
            "PostgreSQL text literals cannot contain a zero byte",
        ));
    }
    let mut out = String::with_capacity(value.len().saturating_add(3));
    out.push_str("E'");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("''"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_budget_check_and_check_rows_share_one_rule() {
        let limits = TextLimits {
            max_rows: 2,
            max_columns: 2,
            max_cells: 4,
            max_cell_bytes: 3,
            max_total_bytes: 8,
        };
        let cols = vec!["a".to_string(), "b".to_string()];
        let ok = vec![vec![Some("x".into()), None], vec![None, Some("yz".into())]];
        assert!(TextBudget::check(&cols, &ok, limits).is_ok());
        assert!(TextBudget::check_rows(&ok, limits).is_ok());
        // Third row, a ragged row, an oversized cell, and too many columns each fail.
        let three = [ok.clone(), vec![vec![None, None]]].concat();
        assert!(TextBudget::check(&cols, &three, limits).is_err());
        assert!(TextBudget::check_rows(&three, limits).is_err());
        assert!(TextBudget::check(&cols, &[vec![Some("x".into())]], limits).is_err());
        assert!(TextBudget::check_rows(&[vec![None, None], vec![None]], limits).is_err());
        assert!(TextBudget::check(&cols, &[vec![Some("long".into()), None]], limits).is_err());
        assert!(TextBudget::check(&["a".into(), "b".into(), "c".into()], &[], limits).is_err());
        // Total bytes: column names count too (a + b = 2, then x + yz = 3 → 5 ≤ 8).
        let full = vec![vec![Some("abc".into()), Some("abc".into())]];
        assert!(TextBudget::check(&cols, &full, limits).is_ok());
        let over = vec![
            vec![Some("abc".into()), Some("abc".into())],
            vec![Some("a".into()), None],
        ];
        assert!(TextBudget::check(&cols, &over, limits).is_err());
    }

    #[test]
    fn retained_budget_charges_container_overhead() {
        // Text alone fits; the per-row and per-cell container overhead does not.
        let limits = TextLimits {
            max_rows: 10,
            max_columns: 10,
            max_cells: 100,
            max_cell_bytes: 100,
            max_total_bytes: 64,
        };
        let cols = vec!["a".to_string()];
        let rows = vec![vec![Some("x".into())]; 3];
        assert!(TextBudget::check(&cols, &rows, limits).is_ok());
        let mut retained = TextBudget::with_overhead(&cols, limits).unwrap();
        let outcome = rows.iter().try_for_each(|row| retained.add_row(row));
        assert!(
            outcome.is_err(),
            "three retained rows exceed 64 bytes once containers count"
        );
    }

    #[test]
    fn postgres_literal_is_independent_of_standard_string_mode() {
        assert_eq!(
            pg_string_literal("quote ' and slash \\ and newline\n").unwrap(),
            "E'quote '' and slash \\\\ and newline\n'"
        );
        assert!(pg_string_literal("zero\0byte").is_err());
    }

    #[test]
    fn identifiers_double_embedded_quotes() {
        assert_eq!(ident("odd\"name"), "\"odd\"\"name\"");
    }

    #[test]
    fn text_budget_rejects_shape_and_bytes_incrementally() {
        let limits = TextLimits {
            max_rows: 1,
            max_columns: 2,
            max_cells: 2,
            max_cell_bytes: 3,
            max_total_bytes: 5,
        };
        let columns = vec!["a".to_string(), "b".to_string()];
        let mut budget = TextBudget::new(&columns, limits).unwrap();
        budget
            .add_row(&[Some("x".into()), Some("yy".into())])
            .unwrap();
        assert!(budget.add_row(&[None, None]).is_err());

        assert!(TextBudget::new(&["wide".into()], limits).is_err());
        let mut ragged = TextBudget::new(&columns, limits).unwrap();
        assert!(ragged.add_row(&[Some("x".into())]).is_err());
    }

    #[test]
    fn transaction_ipc_contract_is_structured_on_success_and_error() {
        let transaction = TransactionStatus {
            state: TransactionState::Failed,
            revision: 7,
            id: Some("tx-3".into()),
            owner: Some("tab-9".into()),
            mode: TransactionMode::Explicit,
            health: TransactionHealth::RecoveryRequired,
        };
        let result = QueryResult {
            outcome: QueryOutcome::Exec {
                message: "OK".into(),
            },
            transaction: transaction.clone(),
        };
        let value = serde_json::to_value(result).unwrap();
        assert_eq!(value["kind"], "exec");
        assert_eq!(value["transaction"]["state"], "failed");
        assert_eq!(value["transaction"]["revision"], 7);
        assert_eq!(value["transaction"]["id"], "tx-3");
        assert_eq!(value["transaction"]["owner"], "tab-9");
        assert_eq!(value["transaction"]["mode"], "explicit");
        assert_eq!(value["transaction"]["health"], "recovery_required");

        let error =
            serde_json::to_value(AppError::new("failed").with_transaction(transaction)).unwrap();
        assert_eq!(error["message"], "failed");
        assert_eq!(error["transaction"]["state"], "failed");
    }
}
