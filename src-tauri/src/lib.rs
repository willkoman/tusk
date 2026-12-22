mod ai;
mod backup;
mod crash;
mod db;
mod ddl;
mod diag;
mod driver;
#[cfg(test)]
mod driver_conformance;
mod export;
mod import;
mod monitor;
mod perms;
mod profiles;
mod query_plan;
mod relgraph;
mod results;
#[cfg(test)]
mod safety_props;
mod script;
mod skills;
mod slack;
mod sqlguard;
mod sqlite_ddl;
mod sqllex;
mod ssh;
#[cfg(test)]
mod ssh_tests;
mod tree;
mod vault;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

use tokio::io::AsyncReadExt;
use tokio::sync::Mutex as AsyncMutex;

use db::{
    AppError, ConnectResult, ConnectionConfig, FetchResponse, QueryOutcome, QueryResult,
    TransactionState, TransactionStatus,
};
use driver::{Backend, CancelHandle, ConnState};
use profiles::Profile;

pub(crate) struct RegisteredConn {
    inner: AsyncMutex<ConnState>,
    closed: AtomicBool,
    /// Immutable copy of the connection's config, taken at registration (a reconnect
    /// re-dials this same config). Readers that only need the destination — the
    /// database monitor's sidecar — take it here instead of through `inner`, which
    /// waits behind whatever query the user is running.
    config: Arc<ConnectionConfig>,
}

type Conn = Arc<RegisteredConn>;

#[derive(Clone)]
struct CancelEntry {
    generation: u64,
    handle: CancelHandle,
    config: ConnectionConfig,
    cancelling: bool,
    completed: Arc<AtomicBool>,
    completed_notify: Arc<tokio::sync::Notify>,
    owner: Option<String>,
    transaction: TransactionStatus,
    /// Cooperative stop flag for long multi-statement operations (backup/restore),
    /// which check it between units. `None` for operations that only rely on the
    /// engine's out-of-band query cancel.
    soft: Option<Arc<AtomicBool>>,
}

struct CancelRegistration<'a> {
    state: &'a AppState,
    id: String,
    generation: u64,
}

impl CancelRegistration<'_> {
    /// Install and return this generation's cooperative cancel flag. `cancel_operation`
    /// sets it, which lets backup/restore stop between statements even on drivers with
    /// no out-of-band query cancel (SQLite/MySQL/SQL Server).
    fn soft_cancel_flag(&self) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut cancels = lock_sync(&self.state.cancels);
        if let Some(entry) = cancels.get_mut(&self.id) {
            if entry.generation == self.generation {
                entry.soft = Some(flag.clone());
            }
        }
        flag
    }
}

impl Drop for CancelRegistration<'_> {
    fn drop(&mut self) {
        self.state
            .complete_cancel_generation(&self.id, self.generation);
    }
}

pub(crate) fn lock_sync<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Ceiling on simultaneously registered connections. Each one holds a live server
/// session (and, for the embedded engines, an OS file lock), so an unbounded registry
/// is a resource leak a stuck reconnect loop could drive. Mirrored in the frontend by
/// `MAX_CONNECTIONS` in `src/connections.ts`.
pub(crate) const MAX_OPEN_CONNECTIONS: usize = 16;

#[derive(Default)]
pub(crate) struct AppState {
    conns: Mutex<HashMap<String, Conn>>,
    /// The connection the workbench currently has focused. Several are open at once,
    /// so this is set explicitly by the frontend (`set_active_connection`) on every
    /// switch, and by `register` for a freshly opened one. It is only a *default*:
    /// the Slack bot binds to a connection id of its own (see `slack::SlackRuntime`).
    active_conn_id: Mutex<Option<String>>,
    // Cancel handles for the *currently running* cancellable operation (export/import)
    // on a connection, keyed by connection id. Kept OUTSIDE the per-connection async
    // Mutex (which the long operation holds for its whole duration) so `cancel_operation`
    // can reach it without blocking. The `CancelToken` opens its own short-lived
    // connection to issue a Postgres CancelRequest; the config is stored so we can build
    // a matching TLS connector for it.
    cancels: Mutex<HashMap<String, CancelEntry>>,
    next_id: AtomicU64,
    next_cancel_generation: AtomicU64,
    /// Database-monitor sidecars, at most one per connection (see `monitor`).
    monitors: monitor::Monitors,
    /// Loaded-row exports in progress, fed one bounded chunk per call.
    row_exports: export::RowExports,
}

impl AppState {
    pub(crate) fn get(&self, id: &str) -> Result<Conn, AppError> {
        self.conns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
            .ok_or_else(|| AppError::new("no such connection"))
    }

    /// Arm cancellation for an operation about to run on `id` (call after `ensure_alive`,
    /// with the current client's token). Generation-aware cleanup must run when it ends.
    pub(crate) fn arm_cancel(
        &self,
        id: &str,
        handle: CancelHandle,
        config: ConnectionConfig,
        owner: Option<&str>,
        transaction: TransactionStatus,
    ) -> Result<CancelRegistration<'_>, AppError> {
        // Hold registry visibility through insertion. Disconnect removes the entry
        // under this same lock, so an already-detached command cannot arm afterwards.
        let conns = lock_sync(&self.conns);
        let Some(conn) = conns.get(id) else {
            return Err(AppError::new("connection is disconnecting"));
        };
        if conn.closed.load(Ordering::Acquire) {
            return Err(AppError::new("connection is disconnecting"));
        }
        let generation = self.next_cancel_generation.fetch_add(1, Ordering::Relaxed);
        let mut cancels = lock_sync(&self.cancels);
        if cancels.get(id).is_some_and(|entry| entry.cancelling) {
            return Err(AppError::new(
                "the previous cancellation is still completing",
            ));
        }
        cancels.insert(
            id.to_string(),
            CancelEntry {
                generation,
                handle,
                config,
                cancelling: false,
                completed: Arc::new(AtomicBool::new(false)),
                completed_notify: Arc::new(tokio::sync::Notify::new()),
                owner: owner.map(str::to_string),
                transaction,
                soft: None,
            },
        );
        drop(cancels);
        drop(conns);
        Ok(CancelRegistration {
            state: self,
            id: id.to_string(),
            generation,
        })
    }

    fn complete_cancel_generation(&self, id: &str, generation: u64) {
        let mut cancels = lock_sync(&self.cancels);
        let Some(entry) = cancels.get(id) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        if entry.cancelling {
            entry.completed.store(true, Ordering::Release);
            entry.completed_notify.notify_waiters();
        } else {
            cancels.remove(id);
        }
    }

    fn begin_cancel(&self, id: &str) -> Option<CancelEntry> {
        let mut cancels = lock_sync(&self.cancels);
        let entry = cancels.get_mut(id)?;
        if entry.cancelling {
            return None;
        }
        entry.cancelling = true;
        // The cooperative flag is NOT raised here: see `raise_soft_cancel`.
        Some(entry.clone())
    }

    /// Stop a cooperative operation at its next unit boundary. Raised only AFTER the
    /// out-of-band cancel has been sent: an export that saw the flag first could reach
    /// a page boundary and send its ROLLBACK while a PostgreSQL CancelRequest was still
    /// in flight, and the request then landed on that ROLLBACK instead.
    fn raise_soft_cancel(entry: &CancelEntry) {
        if let Some(flag) = &entry.soft {
            flag.store(true, Ordering::Release);
        }
    }

    fn abort_cancel_generation(&self, id: &str, generation: u64) {
        let mut cancels = lock_sync(&self.cancels);
        let Some(entry) = cancels.get_mut(id) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        if entry.completed.load(Ordering::Acquire) {
            cancels.remove(id);
        } else {
            entry.cancelling = false;
        }
    }

    fn finish_cancel_generation(&self, id: &str, generation: u64) {
        let mut cancels = lock_sync(&self.cancels);
        if cancels.get(id).map(|entry| entry.generation) == Some(generation) {
            cancels.remove(id);
        }
    }
    fn clear_cancel(&self, id: &str) {
        lock_sync(&self.cancels).remove(id);
    }
    #[cfg(test)]
    fn cancel_entry(&self, id: &str) -> Option<CancelEntry> {
        lock_sync(&self.cancels).get(id).cloned()
    }
    /// Refuse a new session before anything is dialled, so a rejected connect never
    /// costs a TCP/TLS handshake or an embedded file lock. `register` re-checks under
    /// the registry lock, which is what actually makes the cap race-free.
    pub(crate) fn check_capacity(&self) -> Result<(), AppError> {
        if lock_sync(&self.conns).len() >= MAX_OPEN_CONNECTIONS {
            return Err(Self::too_many());
        }
        Ok(())
    }

    fn too_many() -> AppError {
        AppError::new(format!(
            "too many open connections ({MAX_OPEN_CONNECTIONS}). Disconnect one before opening another."
        ))
    }

    fn register(&self, backend: Backend, read_only: bool) -> Result<String, AppError> {
        let id = format!("conn-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let config = Arc::new(backend.config().clone());
        let conn = Arc::new(RegisteredConn {
            inner: AsyncMutex::new(ConnState::new(backend, read_only)),
            closed: AtomicBool::new(false),
            config,
        });
        {
            let mut conns = lock_sync(&self.conns);
            // Checked again under the lock: two connects racing past `check_capacity`
            // must not both land. The loser's backend drops here, closing its session.
            if conns.len() >= MAX_OPEN_CONNECTIONS {
                return Err(Self::too_many());
            }
            conns.insert(id.clone(), conn);
        }
        *lock_sync(&self.active_conn_id) = Some(id.clone());
        Ok(id)
    }

    /// The connection's config without taking its session lock (see
    /// `RegisteredConn::config`).
    pub(crate) fn config_snapshot(&self, id: &str) -> Result<Arc<ConnectionConfig>, AppError> {
        let conns = lock_sync(&self.conns);
        match conns.get(id) {
            Some(conn) if !conn.closed.load(Ordering::Acquire) => Ok(conn.config.clone()),
            _ => Err(AppError::new("no such connection")),
        }
    }

    /// Run `f` while holding the registry lock, only if `id` is still registered and
    /// open. Work that must be visible to `disconnect` (a monitor sidecar it has to
    /// stop) is installed inside `f`, so it either lands before the disconnect sees
    /// the registry or is refused.
    pub(crate) fn while_registered<R>(
        &self,
        id: &str,
        f: impl FnOnce() -> R,
    ) -> Result<R, AppError> {
        let conns = lock_sync(&self.conns);
        match conns.get(id) {
            Some(conn) if !conn.closed.load(Ordering::Acquire) => Ok(f()),
            _ => Err(AppError::new("connection is disconnected")),
        }
    }

    /// Point `active()` at the connection the workbench has focused. Unknown ids are
    /// rejected rather than clearing the binding, so a stale switch cannot silently
    /// make "the active connection" mean something else.
    pub(crate) fn set_active(&self, id: &str) -> Result<(), AppError> {
        if !lock_sync(&self.conns).contains_key(id) {
            return Err(AppError::new("no such connection"));
        }
        *lock_sync(&self.active_conn_id) = Some(id.to_string());
        Ok(())
    }

    /// The connection the workbench has focused, falling back to the sole registered
    /// one. This is a *default* for newly bound work (a Slack bot start), never the
    /// resolution used to run an already-bound job — those carry their own id.
    pub(crate) fn active(&self) -> Result<(String, Conn), AppError> {
        let active = lock_sync(&self.active_conn_id).clone();
        let conns = lock_sync(&self.conns);
        if let Some(id) = active {
            if let Some(c) = conns.get(&id) {
                return Ok((id, c.clone()));
            }
        }
        if conns.len() == 1 {
            if let Some((k, v)) = conns.iter().next() {
                return Ok((k.clone(), v.clone()));
            }
        }
        Err(AppError::new(
            "no active database connection in Tusk. Connect to a database first.",
        ))
    }
}

/// Re-open the connection if the client was dropped — idle timeout, server restart,
/// or a network drop that TCP keepalives surfaced as `is_closed`. Resets cursor
/// state since a fresh connection has none. Never caps query duration.
pub(crate) async fn ensure_alive(c: &mut ConnState) -> Result<(), AppError> {
    if c.transaction.state == TransactionState::Lost {
        return Err(
            AppError::new("manual transaction session was lost; disconnect and reconnect")
                .with_transaction(c.transaction.clone()),
        );
    }
    if c.transaction.owns_session() && c.backend.manual_session_ended() {
        c.mark_transaction_lost();
        return Err(AppError::new(
            "the database ended the manual transaction unexpectedly; reconnect required",
        )
        .with_transaction(c.transaction.clone()));
    }
    if c.backend.is_closed() {
        if c.transaction.owns_session() {
            c.mark_transaction_lost();
            return Err(AppError::new(
                "connection was lost during a manual transaction; reconnect required",
            )
            .with_transaction(c.transaction.clone()));
        }
        c.backend.reopen().await?;
    }
    Ok(())
}

/// A locked connection for the duration of one command. On drop (every return path,
/// including `?`) it releases an embedded connection that no longer needs to be held —
/// a file-backed DuckDB otherwise keeps an exclusive OS file lock while idle, blocking
/// other tools/processes from opening the file. Re-opened lazily by `ensure_alive` on the
/// next command. Deref(Mut) makes it a drop-in for the raw `MutexGuard<ConnState>`.
pub(crate) struct ConnGuard<'a> {
    inner: tokio::sync::MutexGuard<'a, ConnState>,
}
impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        self.inner
            .backend
            .release_idle(self.inner.transaction.owns_session());
    }
}
impl std::ops::Deref for ConnGuard<'_> {
    type Target = ConnState;
    fn deref(&self) -> &ConnState {
        &self.inner
    }
}
impl std::ops::DerefMut for ConnGuard<'_> {
    fn deref_mut(&mut self) -> &mut ConnState {
        &mut self.inner
    }
}
pub(crate) async fn lock_conn(conn: &Conn) -> Result<ConnGuard<'_>, AppError> {
    if conn.closed.load(Ordering::Acquire) {
        return Err(AppError::new("connection is disconnected"));
    }
    let inner = conn.inner.lock().await;
    if conn.closed.load(Ordering::Acquire) {
        return Err(AppError::new("connection is disconnected"));
    }
    Ok(ConnGuard { inner })
}

const DEFAULT_PAGE_SIZE: u32 = 1000;
const MAX_PAGE_SIZE: u32 = 50_000;
const MAX_SQL_BYTES: usize = 20 * 1024 * 1024;
const MAX_TEXT_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_HISTORY_BYTES: usize = 10 * 1024 * 1024;
const MAX_TRANSACTION_OWNER_BYTES: usize = 256;

fn validate_transaction_owner(owner: &str) -> Result<(), AppError> {
    if owner.trim().is_empty() || owner.len() > MAX_TRANSACTION_OWNER_BYTES {
        return Err(AppError::new(format!(
            "transaction owner must be between 1 and {MAX_TRANSACTION_OWNER_BYTES} bytes"
        )));
    }
    Ok(())
}

fn checked_page_size(page: Option<u32>) -> Result<u32, AppError> {
    let page = page.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&page) {
        return Err(AppError::new(format!(
            "page size must be between 1 and {MAX_PAGE_SIZE}"
        )));
    }
    Ok(page)
}

fn validate_sql_size(sql: &str) -> Result<(), AppError> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(AppError::new(format!(
            "SQL exceeds the {MAX_SQL_BYTES}-byte limit"
        )));
    }
    Ok(())
}

/// Rows the frontend hands in (loaded-row export): the shared shape, a wider row count.
fn validate_tabular_payload(
    columns: &[String],
    rows: &[Vec<Option<String>>],
) -> Result<(), AppError> {
    if columns.is_empty() {
        return Err(AppError::new("a row payload needs at least one column"));
    }
    db::TextBudget::check(columns, rows, db::IPC_PAYLOAD_LIMITS)
}

/// A query's first page, re-checked before it crosses IPC (the driver already
/// collected it under the same limits; this is the belt).
fn validate_result_page(columns: &[String], rows: &[Vec<Option<String>>]) -> Result<(), AppError> {
    db::TextBudget::check(columns, rows, db::USER_TEXT_LIMITS)
}

/// A fetched continuation page: same limits, width taken from the rows.
fn validate_fetch_page(rows: &[Vec<Option<String>>]) -> Result<(), AppError> {
    db::TextBudget::check_rows(rows, db::USER_TEXT_LIMITS)
}

/// Open a backend, register it, and record in the diagnostics log how long the
/// connect took plus two trivial round trips on the new session. Those two are the
/// network's share of every later query: a run that takes far longer than a ping
/// is waiting on the server or on Tusk, not on the wire. Embedded engines skip the
/// probe. Only fixed words, flags and the server's version string are logged —
/// never the host, user or database.
async fn open_logged(
    state: &AppState,
    config: &ConnectionConfig,
    saved_profile: bool,
) -> Result<ConnectResult, AppError> {
    let read_only = config.read_only;
    let via_ssh = config.tunnelled();
    let mut span = diag::Span::start("connect", "");
    span.set(
        "engine",
        match config.driver.as_deref() {
            Some("duckdb") => "duckdb",
            Some("sqlite") => "sqlite",
            Some("mysql") => "mysql",
            Some("mssql") => "mssql",
            _ => "postgres",
        },
    );
    span.set(
        "sslmode",
        match config.sslmode.as_deref() {
            Some("disable") => "disable",
            Some("require") => "require",
            Some("verify-full") => "verify-full",
            Some("prefer") | None => "prefer",
            Some(_) => "other",
        },
    );
    span.set("ssh", via_ssh);
    span.set("read_only", read_only);
    span.set("saved_profile", saved_profile);
    let (backend, server_version) = match driver::connect(config).await {
        Ok(opened) => opened,
        Err(error) => {
            span.lap("connect");
            span.finish(false);
            return Err(error);
        }
    };
    span.lap("connect");
    let mut pings = Vec::new();
    for _ in 0..2 {
        match backend.ping().await {
            Some(took) => pings.push(diag::ms(took)),
            None => break,
        }
    }
    if !pings.is_empty() {
        span.set("ping_ms", pings);
    }
    span.set(
        "server",
        server_version
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect::<String>(),
    );
    let registered = state.register(backend, read_only);
    if let Ok(id) = &registered {
        span.set("conn", id.as_str());
    }
    span.finish(registered.is_ok());
    Ok(ConnectResult {
        connection_id: registered?,
        server_version,
        read_only,
        via_ssh,
    })
}

#[tauri::command]
async fn connect(
    state: tauri::State<'_, AppState>,
    config: ConnectionConfig,
) -> Result<ConnectResult, AppError> {
    state.check_capacity()?;
    open_logged(&state, &config, false).await
}

#[tauri::command]
async fn connect_profile(
    state: tauri::State<'_, AppState>,
    app: tauri::AppHandle,
    id: String,
) -> Result<ConnectResult, AppError> {
    state.check_capacity()?;
    let p = profiles::load_all(&app)?
        .into_iter()
        .find(|x| x.id == id)
        .ok_or_else(|| AppError::new("no such profile"))?;
    // Embedded drivers have no password, and neither does Windows authentication —
    // skip the keychain entirely.
    let passwordless = matches!(p.driver.as_deref(), Some("duckdb") | Some("sqlite"))
        || p.auth.as_deref() == Some(db::WINDOWS_AUTH);
    let password = if passwordless {
        None
    } else {
        profiles::get_password(&id)
    };
    if !passwordless && p.save_password && password.as_deref().unwrap_or("").is_empty() {
        return Err(AppError::new(
            "couldn't read the saved password from the keychain. Reconnect via the form, or save the connection again.",
        ));
    }
    // The SSH secret lives under its own keychain account and is loaded the same way:
    // server-side only, never handed back to the frontend.
    let mut ssh = p.ssh.clone();
    if let Some(ssh) = ssh.as_mut() {
        if p.save_ssh_secret {
            let secret = profiles::get_ssh_secret(&id).unwrap_or_default();
            if secret.is_empty() && !matches!(ssh.auth_method(), Ok(ssh::SshAuth::Agent)) {
                return Err(AppError::new(
                    "couldn't read the saved SSH secret from the keychain. Reconnect via the form, or save the connection again.",
                ));
            }
            ssh.set_secret(secret);
        }
    }
    let config = ConnectionConfig {
        auth: p.auth.clone(),
        driver: p.driver.clone(),
        host: p.host,
        port: p.port,
        user: p.user,
        password: password.unwrap_or_default(),
        dbname: p.dbname,
        sslmode: p.sslmode,
        read_only: p.read_only,
        path: p.path.clone(),
        ssh,
    };
    open_logged(&state, &config, true).await
}

/// Point the backend's "active connection" at the one the workbench has focused.
/// Called on every connection switch; it only supplies the default binding for work
/// that is not already pinned to an id (a Slack bot start).
#[tauri::command]
async fn set_active_connection(
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<(), AppError> {
    state.set_active(&connection_id)
}

/// Record an SSH host key the user explicitly accepted after seeing its fingerprint.
/// Only reachable from the unknown-host prompt; a CHANGED key never offers this path.
#[tauri::command]
async fn ssh_trust_host(host: String, port: u16, fingerprint: String) -> Result<(), AppError> {
    ssh::trust_host(&host, port, &fingerprint)
}

#[tauri::command]
async fn disconnect(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<(), AppError> {
    let result = disconnect_registered(&state, &connection_id).await;
    // Closing one connection must not disturb the others, but the Slack bot runs
    // against exactly one — if that is the one going away, stop it loudly instead of
    // leaving a "connected" badge over a bot that can only answer with errors. Only
    // on a clean disconnect: a failed one leaves the connection open, and a bot
    // stopped for a session that is still there would be a worse surprise.
    if result.is_ok() {
        slack::on_connection_closed(&app, &connection_id);
    }
    result
}

async fn disconnect_registered(state: &AppState, connection_id: &str) -> Result<(), AppError> {
    {
        let mut active = lock_sync(&state.active_conn_id);
        if active.as_deref() == Some(connection_id) {
            *active = None;
        }
    }
    let removed = lock_sync(&state.conns).remove(connection_id);
    // The monitor sidecar goes with its connection. Stopped after the registry
    // removal so a racing `monitor_start` cannot install one behind us.
    state.monitors.stop(connection_id, None);
    if let Some(conn) = removed {
        conn.closed.store(true, Ordering::Release);
        // Remove registry visibility first, then best-effort cancel any operation that
        // already armed itself. A command that raced before removal may still hold its
        // Arc; waiting for its lock below makes disconnect deterministic.
        if let Some(entry) = state.begin_cancel(connection_id) {
            let _ = entry.handle.clone().cancel(&entry.config).await;
            AppState::raise_soft_cancel(&entry);
        }
        let mut c = conn.inner.lock().await;
        if c.transaction.owns_session() {
            c.backend.rollback_manual().await;
        } else {
            c.backend.rollback_cursor().await;
        }
    }
    // Clear after the removed connection is quiescent so a racing operation cannot arm
    // a stale handle after an earlier clear.
    state.clear_cancel(connection_id);
    Ok(())
}

#[tauri::command]
async fn list_profiles(app: tauri::AppHandle) -> Result<Vec<Profile>, AppError> {
    profiles::load_all(&app)
}

#[tauri::command]
async fn save_profile(
    app: tauri::AppHandle,
    profile: Profile,
    password: Option<String>,
    ssh_secret: Option<String>,
) -> Result<Profile, AppError> {
    profiles::upsert(&app, profile, password, ssh_secret)
}

#[tauri::command]
async fn delete_profile(app: tauri::AppHandle, id: String) -> Result<(), AppError> {
    profiles::delete(&app, &id)
}

#[tauri::command]
async fn run_query(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    owner_id: String,
    sql: String,
    page_size: Option<u32>,
    search_path: Option<String>,
) -> Result<QueryResult, AppError> {
    validate_transaction_owner(&owner_id)?;
    let mut span = diag::Span::start("run_query", &connection_id);
    span.set("sql_bytes", sql.len());
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    // Time spent waiting for another command on this connection (a metadata read,
    // server lint, a page fetch) to let go of the session.
    span.lap("lock");
    // A run takes over the single result stream (exec_plan closes the old cursor
    // and clears `stream_owner`), so only the manual-transaction owner gate applies
    // here — otherwise one tab's unfinished page would lock every other tab out.
    c.require_transaction_owner(&owner_id)?;
    let reopened = c.backend.is_closed();
    ensure_alive(&mut c)
        .await
        .map_err(|error| error.with_transaction(c.transaction.clone()))?;
    span.lap("alive");
    span.set("reopened", reopened);
    validate_sql_size(&sql).map_err(|error| error.with_transaction(c.transaction.clone()))?;
    let page = checked_page_size(page_size)
        .map_err(|error| error.with_transaction(c.transaction.clone()))?;
    // Everything decided before the backend is touched is one pure value: lexing,
    // lifecycle preflight, the read-only verdict, the execution path.
    let Some(plan) = query_plan::plan(&sql, c.transaction_engine(), &c.transaction, c.read_only)
        .map_err(|error| error.with_transaction(c.transaction.clone()))?
    else {
        return Ok(QueryResult {
            outcome: QueryOutcome::Exec {
                message: "OK (nothing to run)".to_string(),
            },
            transaction: c.transaction.clone(),
        });
    };
    span.lap("plan");
    span.set("statements", plan.items.len());
    span.set(
        "path",
        match plan.path {
            query_plan::Path::Single { cursorable: true } => "cursor",
            query_plan::Path::Single { cursorable: false } => "single",
            query_plan::Path::AtomicScript => "script",
            query_plan::Path::Sequence => "sequence",
        },
    );
    if let Some(script::Item::Sql(first)) = plan.items.first() {
        let word = script::first_word_for(first, c.transaction_engine());
        span.set("statement", diag::statement_kind(&word));
    }
    span.set("in_transaction", c.transaction.owns_session());
    // Arm cancellation so the Run button can interrupt this query (Postgres CancelRequest)
    // by re-clicking. Armed after ensure_alive so the handle matches the live backend; the
    // handle lives outside the per-connection lock we hold here so `cancel_operation` reaches it.
    let cancel_registration = state
        .arm_cancel(
            &connection_id,
            c.backend.cancel_handle(),
            c.backend.config().clone(),
            Some(&owner_id),
            c.transaction.clone(),
        )
        .map_err(|error| error.with_transaction(c.transaction.clone()))?;
    let out = match exec_plan(&mut c, &plan, page, &search_path, &owner_id).await {
        Ok(outcome) => Ok(QueryResult {
            outcome,
            transaction: c.transaction.clone(),
        }),
        Err(e) => match c.settle_failure() {
            // Never replay a statement after it reached the server. Even read-only SQL may
            // call volatile functions or external systems, so its effects are ambiguous.
            // `ensure_alive` reconnects before the user's next explicit run instead.
            query_plan::FailureKind::Lost => Err(AppError::new(format!(
                "connection dropped while the query was running and the outcome is unknown. Verify database state before retrying ({}).",
                e.message
            ))
            .with_transaction(c.transaction.clone())),
            // Server-unwound (SQL Server deadlock victim / XACT_ABORT): nothing is lost
            // and nothing needs reconnecting, so the statement's own error is reported
            // with the tab back at Idle. Recovery-required and plain failures likewise
            // carry the settled status.
            _ => Err(e.with_transaction(c.transaction.clone())),
        },
    };
    // Server + network + decoding the first page; everything before it was local.
    span.lap("exec");
    match &out {
        Ok(QueryResult {
            outcome:
                QueryOutcome::Rows {
                    columns,
                    rows,
                    done,
                    ..
                },
            ..
        }) => {
            span.set("rows", rows.len());
            span.set("columns", columns.len());
            span.set("done", *done);
            let bytes: usize = rows
                .iter()
                .flatten()
                .map(|cell| cell.as_ref().map_or(0, String::len))
                .sum();
            span.set("cell_bytes", bytes);
        }
        Ok(_) => {}
        Err(error) => span.set("cancelled", error.cancelled == Some(true)),
    }
    span.finish(out.is_ok());
    drop(c);
    drop(cancel_registration);
    out
}

/// Execute a plan. Routing and the read-only verdict were decided in `query_plan`;
/// this only closes the old stream, applies the search path, and runs.
async fn exec_plan(
    c: &mut ConnState,
    plan: &query_plan::QueryPlan,
    page: u32,
    search_path: &Option<String>,
    owner: &str,
) -> Result<QueryOutcome, AppError> {
    let manual = c.transaction.owns_session();
    let search = plan.apply_search_path.then_some(search_path);
    // A plain single statement ends the old stream and applies the search path
    // inside `run_editor_single`, which batches both into a PostgreSQL cursor run.
    let plain_single =
        matches!(plan.path, query_plan::Path::Single { .. }) && plan.actions[0].is_none();
    if !plain_single {
        c.backend.close_stream(manual).await?;
        if let Some(schema) = search {
            c.backend.apply_search_path(schema).await?;
        }
    }
    c.stream_owner = None;

    // A single plain statement runs interactively (streaming result grid).
    if let query_plan::Path::Single { cursorable } = plan.path {
        let script::Item::Sql(stmt) = &plan.items[0] else {
            unreachable!("a Single plan is one SQL statement");
        };
        let trimmed = stmt.trim();
        let out = if let Some(action) = plan.actions[0] {
            let mode = c.transaction.mode;
            let owned_before = c.transaction.owns_session();
            let result = c
                .backend
                .run_transaction_statement(trimmed, action, mode)
                .await;
            let out = match result {
                Ok(out) => out,
                Err(error) => {
                    if !owned_before {
                        c.backend.rollback_manual().await;
                    }
                    return Err(error);
                }
            };
            c.apply_transaction_action(action, owner);
            out
        } else {
            c.backend
                .run_editor_single(
                    trimmed,
                    page,
                    cursorable,
                    manual.then_some(c.transaction.mode),
                    search,
                )
                .await?
        };
        if let QueryOutcome::Rows { columns, rows, .. } = &out {
            if let Err(e) = validate_result_page(columns, rows) {
                c.backend.close_stream(c.transaction.owns_session()).await?;
                return Err(e);
            }
        }
        if matches!(&out, QueryOutcome::Rows { done: false, .. }) {
            c.stream_owner = Some(owner.to_string());
        }
        return Ok(out);
    }

    if plan.path == query_plan::Path::AtomicScript {
        // Preserve the app-owned atomic wrapper for ordinary idle scripts.
        let message = c.backend.run_script(&plan.items, c.read_only).await?;
        return Ok(QueryOutcome::Exec { message });
    }

    let mut statements = 0u64;
    let mut copied = 0u64;
    for (item, action) in plan.items.iter().zip(&plan.actions) {
        match item {
            script::Item::Sql(sql) => {
                let trimmed = sql.trim();
                if let Some(action) = action {
                    let mode = c.transaction.mode;
                    let owned_before = c.transaction.owns_session();
                    let result = c
                        .backend
                        .run_transaction_statement(trimmed, *action, mode)
                        .await;
                    if let Err(error) = result {
                        if !owned_before {
                            c.backend.rollback_manual().await;
                        }
                        return Err(error);
                    }
                    c.apply_transaction_action(*action, owner);
                } else if c.transaction.owns_session() {
                    c.backend
                        .run_manual_single(trimmed, page, false, c.transaction.mode)
                        .await?;
                } else {
                    c.backend.run_single(trimmed, page, false).await?;
                }
            }
            script::Item::Copy { stmt, data } => {
                copied = copied.saturating_add(c.backend.run_manual_copy(stmt, data).await?);
            }
        }
        statements = statements.saturating_add(1);
    }
    Ok(QueryOutcome::Exec {
        message: format!("{statements} statements run, {copied} rows copied"),
    })
}

#[tauri::command]
async fn fetch_more(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    owner_id: String,
    page_size: Option<u32>,
) -> Result<FetchResponse, AppError> {
    validate_transaction_owner(&owner_id)?;
    let mut span = diag::Span::start("fetch_more", &connection_id);
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    span.lap("lock");
    c.require_owner(&owner_id)?;
    let was_streaming = c.backend.cursor_open();
    ensure_alive(&mut c)
        .await
        .map_err(|error| error.with_transaction(c.transaction.clone()))?;
    let page = checked_page_size(page_size)
        .map_err(|error| error.with_transaction(c.transaction.clone()))?;
    // A live stream whose connection had to be re-opened (idle timeout, server restart,
    // or a network drop surfaced by TCP keepalives) has lost its server-side cursor — it
    // lived in a transaction on the old connection. Don't silently report `done`: that
    // truncates the result with no indication. Surface the break so the UI can show it;
    // the user re-runs to load the rest.
    if was_streaming && !c.backend.cursor_open() {
        c.mark_transaction_lost();
        return Err(AppError::new(
            "connection dropped mid-stream and the result is incomplete. Re-run the query to load the rest.",
        )
        .with_transaction(c.transaction.clone()));
    }
    if !c.backend.cursor_open() {
        // A stream that finished naturally already released its owner. An owner that is
        // still registered means something else (a metadata command, sidebar DDL, an
        // export or import) rolled the cursor back underneath it: report that
        // explicitly so the UI never presents the partial rows as the full result.
        let interrupted = c.stream_owner.take().is_some();
        return Ok(FetchResponse {
            rows: vec![],
            done: true,
            interrupted,
            transaction: c.transaction.clone(),
        });
    }
    let cancel_registration = state
        .arm_cancel(
            &connection_id,
            c.backend.cancel_handle(),
            c.backend.config().clone(),
            Some(&owner_id),
            c.transaction.clone(),
        )
        .map_err(|error| error.with_transaction(c.transaction.clone()))?;
    let result = c.backend.fetch_page(page).await;
    span.lap("exec");
    if let Ok(page) = &result {
        span.set("rows", page.rows.len());
        span.set("done", page.done);
    }
    span.finish(result.is_ok());
    let result = match result {
        Ok(page) => {
            if let Err(e) = validate_fetch_page(&page.rows) {
                if c.transaction.owns_session() {
                    let _ = c.backend.close_stream(true).await;
                } else {
                    c.backend.rollback_cursor().await;
                }
                Err(e)
            } else {
                Ok(page)
            }
        }
        Err(e) => {
            if c.transaction.owns_session() {
                let _ = c.backend.close_stream(true).await;
            } else {
                c.backend.rollback_cursor().await;
            }
            Err(e)
        }
    };
    let result = match result {
        Ok(page) => {
            if page.done {
                c.stream_owner = None;
            }
            Ok(FetchResponse {
                rows: page.rows,
                done: page.done,
                interrupted: false,
                transaction: c.transaction.clone(),
            })
        }
        Err(error) => {
            c.settle_failure();
            Err(error.with_transaction(c.transaction.clone()))
        }
    };
    drop(c);
    drop(cancel_registration);
    result
}

/// One diagnostic from `validate_sql`: a statement that failed to PREPARE.
#[derive(serde::Serialize)]
struct StmtDiag {
    stmt_index: usize,
    message: String,
    /// 1-based char offset within the statement, mapped back from Postgres.
    position: Option<i32>,
}

/// Statements PREPARE legitimately rejects (DDL / utility / transaction control) —
/// skip those. Everything else is PREPAREd, so an unrecognized leading word
/// (`SELCT …`) gets a real parser diagnostic instead of being silently skipped
/// (the old allow-list meant a misspelled first keyword produced no lint at all).
fn is_prepareable(sql: &str) -> bool {
    const SKIP: &[&str] = &[
        "create",
        "alter",
        "drop",
        "truncate",
        "grant",
        "revoke",
        "comment",
        "set",
        "reset",
        "show",
        "copy",
        "vacuum",
        "analyze",
        "analyse",
        "begin",
        "start",
        "commit",
        "end",
        "rollback",
        "abort",
        "savepoint",
        "release",
        "do",
        "call",
        "declare",
        "fetch",
        "move",
        "close",
        "prepare",
        "execute",
        "deallocate",
        "listen",
        "notify",
        "unlisten",
        "lock",
        "reindex",
        "cluster",
        "refresh",
        "checkpoint",
        "discard",
        "import",
        "security",
        "explain",
    ];
    let t = script::effective_start(sql).to_ascii_lowercase();
    if t.is_empty() || t.starts_with('\\') {
        return false; // comment-only or psql meta-command
    }
    // First word = leading alphabetic run ("explain(analyze)" → "explain").
    let first: String = t.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    !SKIP.contains(&first.as_str())
}

/// PREPARE rejects statements with bind parameters ("could not determine data type
/// of parameter $1"), which would be a false-positive lint — skip those statements.
/// Also treats `:name` and DB-API `%s` (prompted at run time) as parameters,
/// scanning OUTSIDE strings/comments/quoted idents/dollar bodies so lookalikes
/// such as `'a:b'`, `::casts`, and `'%s'` don't trigger it.
fn has_bind_params(sql: &str) -> bool {
    use crate::sqllex::{self, Kind};
    let b = sql.as_bytes();
    let n = b.len();
    let byte = |k: usize| b.get(k).copied().unwrap_or(b' ');
    // `validate_sql` PREPAREs on PostgreSQL only, so this reads PostgreSQL's lexis.
    for t in sqllex::tokens(sql, crate::script::TransactionEngine::Postgres) {
        if t.kind != Kind::Punct {
            continue;
        }
        let i = t.start;
        let (prev, next) = (if i > 0 { b[i - 1] } else { b' ' }, byte(i + 1));
        match b[i] {
            b'$' if next.is_ascii_digit() => return true, // $1-style
            // `::cast` is two colons; word-adjacent colons aren't params either.
            b':' if next != b':'
                && prev != b':'
                && (next.is_ascii_alphabetic() || next == b'_')
                && !(prev.is_ascii_alphanumeric()
                    || prev == b'_'
                    || prev == b'"'
                    || prev == b'\''
                    || prev == b']') =>
            {
                return true; // :name-style
            }
            b'%' if next == b's' && i + 1 < n => {
                let after = byte(i + 2);
                // Match the frontend scanner: `%%s` is escaped, `a%s` is compact
                // modulo, and `%sfoo` is an identifier lookalike.
                let adjacent_prev = prev.is_ascii_alphanumeric()
                    || prev == b'_'
                    || prev == b'"'
                    || prev == b'\''
                    || prev == b']'
                    || prev == b')';
                if prev != b'%'
                    && !adjacent_prev
                    && !(after.is_ascii_alphanumeric() || after == b'_')
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod bind_param_tests {
    use super::{
        checked_page_size, disconnect_registered, exec_plan, has_bind_params, lock_conn, lock_sync,
        persist_export_temp, validate_fetch_page, validate_result_page, validate_sql_size,
        validate_tabular_payload, AppError, AppState, CancelHandle, ConnState, ConnectionConfig,
        TransactionStatus, MAX_OPEN_CONNECTIONS, MAX_SQL_BYTES,
    };
    use crate::driver;
    use std::sync::atomic::Ordering;

    #[test]
    fn detects_supported_bind_styles() {
        assert!(has_bind_params("SELECT $1"));
        assert!(has_bind_params("SELECT :name"));
        assert!(has_bind_params("SELECT 1 WHERE 1 = ANY(%s::int[])"));
    }

    #[test]
    fn ignores_masked_and_lookalike_format_params() {
        for sql in [
            "SELECT '%s'",
            "SELECT \"%s\"",
            "SELECT 1 -- %s",
            "SELECT /* %s */ 1",
            "DO $fn$ SELECT %s $fn$",
            "SELECT %%s",
            "SELECT a%s",
            "SELECT %sfoo",
        ] {
            assert!(!has_bind_params(sql), "unexpected bind param in {sql}");
        }
    }

    #[test]
    fn page_size_rejects_zero_and_unbounded_requests() {
        assert_eq!(checked_page_size(None).unwrap(), 1000);
        assert_eq!(checked_page_size(Some(1)).unwrap(), 1);
        assert_eq!(checked_page_size(Some(50_000)).unwrap(), 50_000);
        assert!(checked_page_size(Some(0)).is_err());
        assert!(checked_page_size(Some(50_001)).is_err());
        assert!(checked_page_size(Some(u32::MAX)).is_err());
    }

    #[test]
    fn ipc_resource_limits_reject_oversized_and_ragged_payloads() {
        assert!(validate_sql_size(&"x".repeat(MAX_SQL_BYTES + 1)).is_err());
        assert!(validate_tabular_payload(&[], &[]).is_err());
        assert!(
            validate_tabular_payload(&["a".into(), "b".into()], &[vec![Some("1".into())]]).is_err()
        );
        assert!(validate_tabular_payload(&["a".into()], &[vec![Some("1".into())]]).is_ok());
        assert!(validate_result_page(
            &["a".into()],
            &[vec![Some(
                "x".repeat(crate::db::USER_TEXT_LIMITS.max_cell_bytes + 1)
            )]]
        )
        .is_err());
        assert!(validate_fetch_page(&[
            vec![Some("1".into())],
            vec![Some("2".into()), Some("ragged".into())],
        ])
        .is_err());
    }

    #[test]
    fn zero_row_command_temp_replaces_stale_destination() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("empty.csv");
        std::fs::write(&destination, "stale").unwrap();
        let temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        std::fs::write(temp.path(), "id\n").unwrap();

        persist_export_temp(temp.into_temp_path(), &destination).unwrap();

        assert_eq!(std::fs::read_to_string(destination).unwrap(), "id\n");
    }

    #[test]
    fn connection_config_rejects_unknown_security_modes_and_ports() {
        let mut cfg = ConnectionConfig {
            auth: None,
            driver: Some("postgres".into()),
            host: "localhost".into(),
            port: 5432,
            user: "u".into(),
            password: String::new(),
            dbname: "d".into(),
            sslmode: Some("verify-full".into()),
            read_only: false,
            path: None,
            ssh: None,
        };
        assert!(cfg.validate().is_ok());
        cfg.sslmode = Some("verfy-full".into());
        assert!(cfg.validate().is_err());
        cfg.sslmode = Some("prefer".into());
        cfg.port = 0;
        assert!(cfg.validate().is_err());
        cfg.driver = Some("oracle".into());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn windows_authentication_is_sql_server_only_and_takes_no_credentials() {
        let mut cfg = ConnectionConfig {
            auth: Some("windows".into()),
            driver: Some("mssql".into()),
            host: "localhost".into(),
            port: 1433,
            user: String::new(),
            password: String::new(),
            dbname: String::new(),
            sslmode: None,
            read_only: false,
            path: None,
            ssh: None,
        };
        assert!(cfg.validate().is_ok());
        assert!(cfg.windows_auth());

        // A user or password would be ignored by SSPI, so it is refused instead of
        // letting the session look like it belongs to the named account.
        cfg.user = "sa".into();
        assert!(cfg.validate().is_err());
        cfg.user.clear();
        cfg.password = "secret".into();
        assert!(cfg.validate().is_err());
        cfg.password.clear();

        for driver in ["postgres", "mysql", "sqlite", "duckdb"] {
            cfg.driver = Some(driver.into());
            assert!(cfg.validate().is_err(), "{driver} accepted Windows auth");
        }
        cfg.driver = Some("mssql".into());

        cfg.auth = Some("kerberos".into());
        assert!(cfg.validate().is_err());
        cfg.auth = Some("password".into());
        assert!(cfg.validate().is_ok());
        assert!(!cfg.windows_auth());
        cfg.auth = None;
        assert!(cfg.validate().is_ok());

        // An absent field is the password login every existing payload means.
        let legacy: ConnectionConfig =
            serde_json::from_str(r#"{"driver":"mssql","host":"h","port":1433,"user":"sa"}"#)
                .unwrap();
        assert!(legacy.auth.is_none());
    }

    fn sqlite_cancel_config() -> ConnectionConfig {
        ConnectionConfig {
            auth: None,
            driver: Some("sqlite".into()),
            host: String::new(),
            port: 1,
            user: String::new(),
            password: String::new(),
            dbname: String::new(),
            sslmode: None,
            read_only: false,
            path: Some(":memory:".into()),
            ssh: None,
        }
    }

    #[tokio::test]
    async fn stale_cancel_cleanup_cannot_remove_new_operation() {
        let state = AppState::default();
        let cfg = sqlite_cancel_config();
        let (backend, _) = driver::connect(&cfg).await.unwrap();
        let id = state.register(backend, false).unwrap();
        let old = state
            .arm_cancel(
                &id,
                CancelHandle::None,
                cfg.clone(),
                None,
                TransactionStatus::default(),
            )
            .unwrap();
        let new = state
            .arm_cancel(
                &id,
                CancelHandle::None,
                cfg,
                None,
                TransactionStatus::default(),
            )
            .unwrap();
        let new_generation = new.generation;
        drop(old);
        assert_eq!(state.cancel_entry(&id).unwrap().generation, new_generation);
        drop(new);
        assert!(state.cancel_entry(&id).is_none());
    }

    #[tokio::test]
    async fn cancelling_generation_blocks_replacement_until_owner_completes() {
        let state = AppState::default();
        let cfg = sqlite_cancel_config();
        let (backend, _) = driver::connect(&cfg).await.unwrap();
        let id = state.register(backend, false).unwrap();
        let registration = state
            .arm_cancel(
                &id,
                CancelHandle::None,
                cfg.clone(),
                None,
                TransactionStatus::default(),
            )
            .unwrap();
        let cancelling = state.begin_cancel(&id).unwrap();
        assert!(state
            .arm_cancel(
                &id,
                CancelHandle::None,
                cfg,
                None,
                TransactionStatus::default(),
            )
            .is_err());
        drop(registration);
        assert!(cancelling.completed.load(Ordering::Acquire));
        assert!(state.cancel_entry(&id).is_some());
        state.finish_cancel_generation(&id, cancelling.generation);
        assert!(state.cancel_entry(&id).is_none());
    }

    #[tokio::test]
    async fn disconnect_rolls_back_manual_transaction_on_owned_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disconnect.sqlite");
        let cfg = ConnectionConfig {
            auth: None,
            driver: Some("sqlite".into()),
            host: String::new(),
            port: 1,
            user: String::new(),
            password: String::new(),
            dbname: String::new(),
            sslmode: None,
            read_only: false,
            path: Some(path.to_string_lossy().into_owned()),
            ssh: None,
        };
        let (mut backend, _) = driver::connect(&cfg).await.unwrap();
        backend
            .run_single("CREATE TABLE t(a INTEGER)", 100, false)
            .await
            .unwrap();
        let state = AppState::default();
        let id = state.register(backend, false).unwrap();
        let conn = state.get(&id).unwrap();
        {
            let mut c = lock_conn(&conn).await.unwrap();
            for sql in ["BEGIN", "INSERT INTO t VALUES (1)"] {
                let plan = crate::query_plan::plan(
                    sql,
                    c.transaction_engine(),
                    &c.transaction,
                    c.read_only,
                )
                .unwrap()
                .unwrap();
                exec_plan(&mut c, &plan, 100, &None, "tab-1").await.unwrap();
            }
        }

        disconnect_registered(&state, &id).await.unwrap();

        let observer = rusqlite::Connection::open(path).unwrap();
        let count: i64 = observer
            .query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn registry_refuses_more_than_the_open_connection_cap() {
        let state = AppState::default();
        let cfg = sqlite_cancel_config();
        let mut ids = Vec::new();
        for _ in 0..MAX_OPEN_CONNECTIONS {
            state.check_capacity().unwrap();
            let (backend, _) = driver::connect(&cfg).await.unwrap();
            ids.push(state.register(backend, false).unwrap());
        }
        // Pre-flight refuses before anything is dialled …
        let refused = state.check_capacity().unwrap_err();
        assert!(
            refused.message.contains(&MAX_OPEN_CONNECTIONS.to_string()),
            "cap error should name the limit: {}",
            refused.message
        );
        // … and register refuses too, which is what makes the cap race-free.
        let (backend, _) = driver::connect(&cfg).await.unwrap();
        assert!(state.register(backend, false).is_err());
        assert_eq!(lock_sync(&state.conns).len(), MAX_OPEN_CONNECTIONS);

        // Freeing one slot lets exactly one more in.
        disconnect_registered(&state, &ids[0]).await.unwrap();
        state.check_capacity().unwrap();
        let (backend, _) = driver::connect(&cfg).await.unwrap();
        let extra = state.register(backend, false).unwrap();
        assert_eq!(lock_sync(&state.conns).len(), MAX_OPEN_CONNECTIONS);
        for id in ids.iter().skip(1).chain(std::iter::once(&extra)) {
            disconnect_registered(&state, id).await.unwrap();
        }
        assert!(lock_sync(&state.conns).is_empty());
    }

    /// Two simultaneously open connections each own their own manual transaction:
    /// independent status/revision/owner, no cross-talk on commit, and disconnecting
    /// one leaves the other's transaction untouched.
    #[tokio::test]
    async fn two_connections_own_independent_transactions() {
        async fn run(c: &mut ConnState, sql: &str, owner: &str) -> Result<(), AppError> {
            let plan =
                crate::query_plan::plan(sql, c.transaction_engine(), &c.transaction, c.read_only)?
                    .expect("statement");
            exec_plan(c, &plan, 100, &None, owner).await.map(|_| ())
        }

        let dir = tempfile::tempdir().unwrap();
        let mut configs = Vec::new();
        for name in ["a.sqlite", "b.sqlite"] {
            let mut cfg = sqlite_cancel_config();
            cfg.path = Some(dir.path().join(name).to_string_lossy().into_owned());
            let (mut backend, _) = driver::connect(&cfg).await.unwrap();
            backend
                .run_single("CREATE TABLE t(a INTEGER)", 100, false)
                .await
                .unwrap();
            configs.push((cfg, backend));
        }
        let state = AppState::default();
        let mut ids = Vec::new();
        for (_, backend) in configs.drain(..) {
            ids.push(state.register(backend, false).unwrap());
        }
        let (a, b) = (ids[0].clone(), ids[1].clone());
        let (conn_a, conn_b) = (state.get(&a).unwrap(), state.get(&b).unwrap());

        {
            let mut ca = lock_conn(&conn_a).await.unwrap();
            run(&mut ca, "BEGIN", "tab-a").await.unwrap();
            run(&mut ca, "INSERT INTO t VALUES (1)", "tab-a")
                .await
                .unwrap();
        }
        {
            let mut cb = lock_conn(&conn_b).await.unwrap();
            run(&mut cb, "BEGIN", "tab-b").await.unwrap();
            run(&mut cb, "INSERT INTO t VALUES (2)", "tab-b")
                .await
                .unwrap();
        }

        {
            let ca = lock_conn(&conn_a).await.unwrap();
            let cb = lock_conn(&conn_b).await.unwrap();
            assert!(ca.transaction.owns_session() && cb.transaction.owns_session());
            assert_eq!(ca.transaction.owner.as_deref(), Some("tab-a"));
            assert_eq!(cb.transaction.owner.as_deref(), Some("tab-b"));
            // Per-connection transaction ids restart at 1, so identity is the PAIR
            // (connection id, transaction id) — never the transaction id alone.
            assert_eq!(ca.transaction.id, cb.transaction.id);
            // Each connection refuses the other's owner tab.
            assert!(ca.require_transaction_owner("tab-b").is_err());
            assert!(cb.require_transaction_owner("tab-a").is_err());
            assert!(ca.require_transaction_owner("tab-a").is_ok());
        }

        // Committing A must not move B's transaction on at all.
        let b_revision = lock_conn(&conn_b).await.unwrap().transaction.revision;
        {
            let mut ca = lock_conn(&conn_a).await.unwrap();
            run(&mut ca, "COMMIT", "tab-a").await.unwrap();
            assert!(!ca.transaction.owns_session());
        }
        {
            let cb = lock_conn(&conn_b).await.unwrap();
            assert!(cb.transaction.owns_session());
            assert_eq!(cb.transaction.revision, b_revision);
        }

        // Disconnecting A rolls back nothing of B's, and B still owns its unit.
        disconnect_registered(&state, &a).await.unwrap();
        {
            let cb = lock_conn(&conn_b).await.unwrap();
            assert!(cb.transaction.owns_session());
            assert_eq!(cb.transaction.owner.as_deref(), Some("tab-b"));
        }
        disconnect_registered(&state, &b).await.unwrap();
    }
}

/// Turn a PREPARE error into a diagnostic, remapping Postgres' 1-based position
/// (relative to the `PREPARE … AS ` wrapper) back into the user's statement.
fn db_error_diag(e: &tokio_postgres::Error, prefix_chars: i32, stmt_index: usize) -> StmtDiag {
    let (message, raw_pos) = match e.as_db_error() {
        Some(db) => {
            let msg = match db.hint() {
                Some(h) => format!("{} (hint: {h})", db.message()),
                None => db.message().to_string(),
            };
            let pos = match db.position() {
                Some(tokio_postgres::error::ErrorPosition::Original(p)) => Some(*p as i32),
                _ => None,
            };
            (msg, pos)
        }
        None => (e.to_string(), None),
    };
    let position = raw_pos.and_then(|p| {
        let adj = p - prefix_chars;
        if adj >= 1 {
            Some(adj)
        } else {
            None
        }
    });
    StmtDiag {
        stmt_index,
        message,
        position,
    }
}

/// Validate each statement by PREPARE-ing it (parse + plan, never execute) and
/// reporting the parser-grade error. Read-only safe; isolated from the streaming
/// cursor; runs in autocommit so a failing statement doesn't poison the next one.
#[tauri::command]
async fn validate_sql(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    sql: String,
    search_path: Option<String>,
) -> Result<Vec<StmtDiag>, AppError> {
    validate_sql_size(&sql)?;
    let mut span = diag::Span::start("validate_sql", &connection_id);
    span.set("sql_bytes", sql.len());
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    span.lap("lock");
    ensure_alive(&mut c).await?;
    c.require_idle("SQL validation")?;
    c.backend.rollback_cursor().await;
    c.backend.apply_search_path(&search_path).await?;
    let client = c.backend.pg()?;
    let _ = client.batch_execute("DEALLOCATE ALL").await;

    let items = script::parse(sql.trim())?;
    let mut diags: Vec<StmtDiag> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let stmt = match item {
            script::Item::Sql(s) => s,
            script::Item::Copy { .. } => continue,
        };
        if !is_prepareable(stmt) || has_bind_params(stmt) {
            continue;
        }
        let name = format!("tusk_validate_{i}");
        let prefix = format!("PREPARE {name} AS ");
        let prefix_chars = prefix.chars().count() as i32;
        match client.batch_execute(&format!("{prefix}{stmt}")).await {
            Ok(()) => {
                let _ = client.batch_execute(&format!("DEALLOCATE {name}")).await;
            }
            Err(e) => diags.push(db_error_diag(&e, prefix_chars, i)),
        }
    }
    span.lap("exec");
    span.set("statements", items.len());
    span.finish(true);
    Ok(diags)
}

#[tauri::command]
async fn list_schema(
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<Vec<tree::TableInfo>, AppError> {
    let mut span = diag::Span::start("list_schema", &connection_id);
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    span.lap("lock");
    ensure_alive(&mut c).await?;
    c.require_idle("schema metadata")?;
    c.backend.rollback_cursor().await;
    span.lap("prepare");
    let out = c.backend.list_tables().await;
    span.lap("exec");
    span.finish(out.is_ok());
    out
}

#[tauri::command]
async fn db_tree(
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<tree::DbTree, AppError> {
    let mut span = diag::Span::start("db_tree", &connection_id);
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    span.lap("lock");
    ensure_alive(&mut c).await?;
    c.require_idle("database metadata")?;
    c.backend.rollback_cursor().await;
    span.lap("prepare");
    let out = c.backend.build_tree().await;
    span.lap("exec");
    span.finish(out.is_ok());
    out
}

#[tauri::command]
async fn table_detail(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    schema: String,
    name: String,
) -> Result<tree::RelationDetail, AppError> {
    let mut span = diag::Span::start("table_detail", &connection_id);
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    span.lap("lock");
    ensure_alive(&mut c).await?;
    c.require_idle("relation metadata")?;
    c.backend.rollback_cursor().await;
    span.lap("prepare");
    let out = c.backend.table_detail(&schema, &name).await;
    span.lap("exec");
    span.finish(out.is_ok());
    out
}

/// A handful of sample rows from a relation, for the AI assistant's context (so it can
/// answer targeted questions about real data without the user pasting any). Read-only;
/// deliberately does NOT roll back the streaming cursor, so it never interrupts an
/// in-flight result.
#[derive(serde::Serialize)]
struct SampleResult {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
}

#[tauri::command]
async fn sample_rows(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    schema: String,
    name: String,
    limit: Option<u32>,
) -> Result<SampleResult, AppError> {
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("sample-row metadata")?;
    let (columns, rows) = c
        .backend
        .sample_rows(&schema, &name, limit.unwrap_or(5))
        .await?;
    validate_result_page(&columns, &rows)?;
    Ok(SampleResult { columns, rows })
}

#[tauri::command]
async fn object_ddl(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    kind: String,
    schema: String,
    name: String,
) -> Result<String, AppError> {
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("DDL metadata")?;
    c.backend.rollback_cursor().await;
    // Multi-engine: PG full reconstruction, SQLite sqlite_master, MySQL SHOW
    // CREATE, DuckDB duckdb_tables()/views() best-effort.
    c.backend.relation_ddl(&kind, &schema, &name).await
}

/// All callable function/procedure names (builtins + user-defined), feeding the
/// editor's unknown-function lint. Empty = engine can't enumerate reliably.
#[tauri::command]
async fn list_functions(
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<Vec<String>, AppError> {
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("function metadata")?;
    c.backend.rollback_cursor().await;
    c.backend.list_functions().await
}

/// FK relationships of one relation (outbound + inbound), for the relationship
/// graph. Best-effort per driver — engines without the catalog answer empty.
#[tauri::command]
async fn table_relationships(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    schema: String,
    name: String,
) -> Result<relgraph::Relationships, AppError> {
    if schema.len() > 1_000 || name.len() > 1_000 {
        return Err(AppError::new("schema or relation name is too long"));
    }
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("relationship metadata")?;
    c.backend.rollback_cursor().await;
    let graph = c.backend.table_relationships(&schema, &name).await?;
    if graph.outbound.len().saturating_add(graph.inbound.len()) > 50_000 {
        return Err(AppError::new(
            "relationship graph exceeds the 50000-edge limit",
        ));
    }
    Ok(graph)
}

/// All FK edges + table summaries of one schema, for the whole-schema ERD.
#[tauri::command]
async fn schema_relationships(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    schema: String,
) -> Result<relgraph::SchemaGraph, AppError> {
    if schema.len() > 1_000 {
        return Err(AppError::new("schema name is too long"));
    }
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("schema relationship metadata")?;
    c.backend.rollback_cursor().await;
    let graph = c.backend.schema_relationships(&schema).await?;
    let columns = graph.tables.iter().map(|t| t.columns.len()).sum::<usize>();
    if graph.tables.len() > 5_000 || graph.edges.len() > 50_000 || columns > 100_000 {
        return Err(AppError::new(
            "schema graph exceeds the 5000-table/50000-edge/100000-column limits",
        ));
    }
    Ok(graph)
}

/// Report what the connected driver supports, so the UI can gate features (hide
/// COPY-import / search-path / etc. where unsupported). PG today; per-driver later.
#[tauri::command]
async fn capabilities(
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<driver::Capabilities, AppError> {
    let conn = state.get(&connection_id)?;
    let c = lock_conn(&conn).await?;
    Ok(c.backend.capabilities())
}

#[tauri::command]
async fn transaction_status(
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<TransactionStatus, AppError> {
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    if c.transaction.owns_session() && c.backend.manual_session_ended() {
        c.mark_transaction_lost();
    }
    Ok(c.transaction.clone())
}

/// The connected role's effective privileges (Postgres). The frontend gates sidebar DDL
/// actions on these; refreshed on every introspection reload.
#[tauri::command]
async fn permissions(
    state: tauri::State<'_, AppState>,
    connection_id: String,
) -> Result<perms::Permissions, AppError> {
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("permission metadata")?;
    c.backend.rollback_cursor().await;
    c.backend.permissions().await
}

/// Immediately cancel the query, fetch, export, or import currently armed on this
/// connection. PostgreSQL uses an out-of-band CancelRequest; the operation command
/// owns rollback and partial-output cleanup. A no-op if nothing is armed.
#[tauri::command]
async fn cancel_operation(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    owner_id: String,
) -> Result<TransactionStatus, AppError> {
    validate_transaction_owner(&owner_id)?;
    let Some(entry) = state.begin_cancel(&connection_id) else {
        let conn = state.get(&connection_id)?;
        let mut c = lock_conn(&conn).await?;
        if c.transaction.owns_session() && c.backend.manual_session_ended() {
            c.mark_transaction_lost();
        }
        c.require_owner(&owner_id)?;
        return Ok(c.transaction.clone());
    };
    if entry
        .owner
        .as_deref()
        .is_some_and(|owner| owner != owner_id)
    {
        state.abort_cancel_generation(&connection_id, entry.generation);
        return Err(AppError::new("in-flight operation is owned by another tab")
            .with_transaction(entry.transaction));
    }
    // A cooperative operation stops on its flag (raised below, after any out-of-band
    // cancel), so the absence of an out-of-band handle is not a failure there.
    let soft = entry.soft.is_some();
    if matches!(entry.handle, CancelHandle::None) && !soft {
        state.abort_cancel_generation(&connection_id, entry.generation);
        return Err(
            AppError::new("this database driver cannot cancel an in-flight query")
                .with_transaction(entry.transaction),
        );
    }
    if let Err(error) = entry.handle.clone().cancel(&entry.config).await {
        if !soft {
            state.abort_cancel_generation(&connection_id, entry.generation);
            return Err(error.with_transaction(entry.transaction));
        }
    }
    AppState::raise_soft_cancel(&entry);

    // Keep the generation tombstone until the owning command has observed the
    // cancellation and released its connection lock. Otherwise a delayed PostgreSQL
    // CancelRequest can land on the next operation using the same backend PID.
    while !entry.completed.load(Ordering::Acquire) {
        let notified = entry.completed_notify.notified();
        tokio::pin!(notified);
        // Register the waiter BEFORE re-checking: `notify_waiters` stores no permit,
        // so a completion landing between an unregistered check and the first poll
        // would be lost and this await would hang forever.
        notified.as_mut().enable();
        if entry.completed.load(Ordering::Acquire) {
            break;
        }
        notified.await;
    }
    state.finish_cancel_generation(&connection_id, entry.generation);
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    if c.transaction.owns_session() && c.backend.manual_session_ended() {
        c.mark_transaction_lost();
    }
    Ok(c.transaction.clone())
}

fn persist_export_temp(
    temp_path: tempfile::TempPath,
    destination: &std::path::Path,
) -> Result<(), AppError> {
    let parent = destination.parent().map(std::path::Path::to_path_buf);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&temp_path)
        .and_then(|file| file.sync_all())
        .map_err(|error| AppError::new(format!("cannot sync export temp file: {error}")))?;
    temp_path.persist(destination).map_err(|error| {
        AppError::new(format!(
            "cannot replace export destination: {}",
            error.error
        ))
    })?;
    #[cfg(unix)]
    if let Some(parent) = parent {
        std::fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| AppError::new(format!("cannot sync export directory: {e}")))?;
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(())
}

/// Export a query's full result to a file (scope=all): the query re-runs server-side
/// and streams to the file. Loaded rows go through `export_rows_begin` instead.
#[tauri::command]
async fn export_to_file(
    state: tauri::State<'_, AppState>,
    connection_id: String,
    sql: String,
    options: export::ExportOptions,
    path: String,
    search_path: Option<String>,
) -> Result<u64, AppError> {
    options.validate()?;
    let destination = std::path::PathBuf::from(&path);
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| AppError::new("export destination must include a parent directory"))?;
    let temp = tempfile::Builder::new()
        .prefix(".tusk-export-")
        .tempfile_in(parent)
        .map_err(|e| AppError::new(format!("cannot create export temp file: {e}")))?;
    if let Ok(meta) = std::fs::metadata(&destination) {
        temp.as_file()
            .set_permissions(meta.permissions())
            .map_err(|e| AppError::new(e.to_string()))?;
    }
    let temp_path = temp.into_temp_path();
    let temp_name = temp_path
        .to_str()
        .ok_or_else(|| AppError::new("export temp path is not valid UTF-8"))?
        .to_string();

    let result = {
        validate_sql_size(&sql)?;
        let id = connection_id;
        let conn = state.get(&id)?;
        let mut c = lock_conn(&conn).await?;
        ensure_alive(&mut c).await?;
        c.require_idle("query export")?;
        // Export streams exactly one query through a cursor. Split (dollar-quote aware)
        // so a multi-statement input can't smuggle extra statements (e.g. a trailing
        // DROP) into the DECLARE … CURSOR FOR.
        let items = script::parse_for_engine(sql.trim(), c.transaction_engine())?;
        script::preflight_transactions(&items, c.transaction_engine(), &c.transaction)?;
        let export_sql = match items.as_slice() {
            [script::Item::Sql(s)] if !s.trim_end_matches(';').trim().is_empty() => {
                s.trim_end_matches(';').trim().to_string()
            }
            _ => {
                return Err(AppError::new(
                    "export streams exactly one SQL query. Select one statement.",
                ))
            }
        };
        let engine = c.transaction_engine();
        if !sqlguard::is_read_only_stmt(&export_sql, engine)
            || !sqlguard::is_cursorable(&export_sql, engine)
        {
            return Err(AppError::new(
                "export can re-run exactly one read-only result query",
            ));
        }
        let cancel_registration = state.arm_cancel(
            &id,
            c.backend.cancel_handle(),
            c.backend.config().clone(),
            None,
            c.transaction.clone(),
        )?;
        // The engine handle interrupts the page being read; this flag stops the export
        // at the next page when the interrupt found nothing running (see
        // `export::export_cancelled`).
        let cancel = cancel_registration.soft_cancel_flag();
        c.backend.rollback_cursor().await;
        c.backend.apply_search_path(&search_path).await?;
        // Scope=all re-runs the query, so the frontend's grid-based bool detection
        // (typed or heuristic over the LOADED rows) can't vouch for rows it never
        // saw. Override with the server-reported column types — exact for the full
        // stream, including expression columns. Best-effort: empty on failure.
        let mut options = options;
        options.bool_cols = c.backend.bool_columns(&export_sql).await;
        // Cancellation covers type discovery and the full stream.
        // PG streams through a server-side cursor (snapshot-consistent);
        // other drivers page via LIMIT/OFFSET through the same sink feeder.
        let result = if matches!(c.backend, driver::Backend::Pg(_)) {
            export::run_export_query(c.backend.pg()?, &export_sql, &options, &temp_name, &cancel)
                .await
        } else {
            export::run_export_paged(&mut c.backend, &export_sql, &options, &temp_name, &cancel)
                .await
        };
        drop(c);
        drop(cancel_registration);
        result
    };
    match result {
        Ok(n) => {
            // Empty exports are still valid files (headers, `[]`, CREATE DDL, or an
            // empty workbook) and must replace stale destination content.
            persist_export_temp(temp_path, &destination)?;
            Ok(n)
        }
        Err(e) => Err(e),
    }
}

/// Start exporting rows the frontend already holds (scope=loaded/selection). The rows
/// follow in chunks through `export_rows_append`, each bounded like any inline
/// payload, so the whole export is not limited by one IPC message; `export_rows_finish`
/// replaces the destination atomically. Returns the session id.
#[tauri::command]
async fn export_rows_begin(
    state: tauri::State<'_, AppState>,
    connection_id: Option<String>,
    columns: Vec<String>,
    options: export::ExportOptions,
    path: String,
) -> Result<u64, AppError> {
    validate_tabular_payload(&columns, &[])?;
    // Loaded rows carry no backend handle. Resolve the source dialect from the
    // connection that produced them; App's frozen-origin check ensures it is current.
    let conn = match connection_id {
        Some(id) => state.get(&id)?,
        None => state.active()?.1,
    };
    let dialect = {
        let c = lock_conn(&conn).await?;
        c.backend.capabilities().kind
    };
    state
        .row_exports
        .begin(columns, options, dialect, &path)
        .await
}

/// One chunk of a loaded-row export, under the inline-payload limits.
#[tauri::command]
async fn export_rows_append(
    state: tauri::State<'_, AppState>,
    session: u64,
    rows: Vec<Vec<Option<String>>>,
) -> Result<(), AppError> {
    if let Err(error) = db::TextBudget::check_rows(&rows, db::IPC_PAYLOAD_LIMITS) {
        state.row_exports.abort(session);
        return Err(error);
    }
    state.row_exports.append(session, rows).await
}

/// Finish a loaded-row export (`abort: false`) or abandon it (`abort: true`, which
/// leaves the destination untouched). Returns the rows written.
#[tauri::command]
async fn export_rows_finish(
    state: tauri::State<'_, AppState>,
    session: u64,
    abort: bool,
) -> Result<u64, AppError> {
    if abort {
        state.row_exports.abort(session);
        return Ok(0);
    }
    state.row_exports.finish(session).await
}

/// Write a native plain-SQL dump of the selected objects. Read-only connections may
/// back up (a dump is a read). Requires an idle session: no manual transaction owns
/// it, and the frontend interrupts any open result stream first.
#[tauri::command]
async fn backup_to_file(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    connection_id: String,
    options: backup::BackupOptions,
    path: String,
) -> Result<backup::BackupSummary, AppError> {
    use tauri::Emitter;
    options.validate()?;
    let version = app.package_info().version.to_string();
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("backup")?;
    c.backend.rollback_cursor().await;
    c.stream_owner = None;
    let cancel_registration = state.arm_cancel(
        &connection_id,
        c.backend.cancel_handle(),
        c.backend.config().clone(),
        None,
        c.transaction.clone(),
    )?;
    let cancel = cancel_registration.soft_cancel_flag();
    let emitter = app.clone();
    let mut progress = move |p: backup::BackupProgress| {
        let _ = emitter.emit("backup-progress", p);
    };
    let result = backup::run_backup(
        &mut c.backend,
        &version,
        &options,
        &path,
        &cancel,
        &mut progress,
    )
    .await;
    drop(c);
    drop(cancel_registration);
    result
}

/// Read the leading bytes of a dump so the restore dialog can show its header
/// (engine / database / generated timestamp) before anything runs.
#[tauri::command]
async fn read_backup_header(path: String) -> Result<backup::BackupFileInfo, AppError> {
    backup::read_header(&path).await
}

/// Replay a dump file onto the connected database, streaming it statement by
/// statement. Blocked on read-only connections and while a manual transaction owns
/// the session; a statement is never replayed after the server may have seen it.
#[tauri::command]
async fn restore_from_file(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    connection_id: String,
    path: String,
    options: backup::RestoreOptions,
) -> Result<backup::RestoreSummary, AppError> {
    use tauri::Emitter;
    let conn = state.get(&connection_id)?;
    let mut c = lock_conn(&conn).await?;
    ensure_alive(&mut c).await?;
    c.require_idle("restore")?;
    if c.read_only {
        return Err(AppError::new(
            "connection is read-only. Restore is blocked.",
        ));
    }
    c.backend.rollback_cursor().await;
    c.stream_owner = None;
    let engine = c.transaction_engine();
    let cancel_registration = state.arm_cancel(
        &connection_id,
        c.backend.cancel_handle(),
        c.backend.config().clone(),
        None,
        c.transaction.clone(),
    )?;
    let cancel = cancel_registration.soft_cancel_flag();
    let emitter = app.clone();
    let mut progress = move |p: backup::RestoreProgress| {
        let _ = emitter.emit("restore-progress", p);
    };
    let result = backup::run_restore(
        &mut c.backend,
        engine,
        &path,
        &options,
        &cancel,
        &mut progress,
    )
    .await;
    drop(c);
    drop(cancel_registration);
    result
}

/// Read a UTF-8 text file by absolute path (the path comes from a native open dialog,
/// i.e. an explicit user gesture). Used by the editor's Open flow.
#[tauri::command]
async fn read_text_file(path: String) -> Result<String, AppError> {
    read_utf8_bounded(
        std::path::Path::new(&path),
        MAX_TEXT_FILE_BYTES as usize,
        "text file",
    )
    .await
}

async fn read_utf8_bounded(
    path: &std::path::Path,
    max: usize,
    label: &str,
) -> Result<String, AppError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| AppError::new(format!("cannot read {}: {e}", path.display())))?;
    let mut bytes = Vec::new();
    file.take((max as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| AppError::new(format!("cannot read {}: {e}", path.display())))?;
    if bytes.len() > max {
        return Err(AppError::new(format!(
            "{label} exceeds the {max}-byte limit"
        )));
    }
    String::from_utf8(bytes).map_err(|_| AppError::new(format!("{label} is not valid UTF-8")))
}

/// Write a UTF-8 text file by absolute path (from a native save dialog). Editor Save flow.
#[tauri::command]
async fn write_text_file(path: String, contents: String) -> Result<(), AppError> {
    if contents.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err(AppError::new(format!(
            "text file exceeds the {MAX_TEXT_FILE_BYTES}-byte limit"
        )));
    }
    atomic_write(std::path::PathBuf::from(path), contents.into_bytes()).await
}

/// The largest PNG `write_image_file` accepts (a Monitor chart is ~100 KiB).
const MAX_IMAGE_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Decode the lowercase/uppercase hex form a PNG crosses IPC in, or `None`.
fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    bytes
        .chunks_exact(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

/// Bytes of a PNG sent as hex, after the size and signature checks.
fn png_from_hex(hex: &str) -> Result<Vec<u8>, AppError> {
    if hex.len() > MAX_IMAGE_FILE_BYTES * 2 {
        return Err(AppError::new(format!(
            "image exceeds the {MAX_IMAGE_FILE_BYTES}-byte limit"
        )));
    }
    let bytes = decode_hex(hex).ok_or_else(|| AppError::new("image data is not valid hex"))?;
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if !bytes.starts_with(&PNG_SIGNATURE) {
        return Err(AppError::new("image data is not a PNG"));
    }
    Ok(bytes)
}

/// Write a PNG by absolute path (from a native save dialog): a Monitor chart image.
#[tauri::command]
async fn write_image_file(path: String, png_hex: String) -> Result<(), AppError> {
    let bytes = png_from_hex(&png_hex)?;
    atomic_write(std::path::PathBuf::from(path), bytes).await
}

#[cfg(test)]
mod image_file_tests {
    use super::{decode_hex, png_from_hex, MAX_IMAGE_FILE_BYTES};

    #[test]
    fn hex_decodes_both_cases_and_rejects_anything_else() {
        assert_eq!(decode_hex("00ffA0"), Some(vec![0x00, 0xff, 0xa0]));
        assert_eq!(decode_hex(""), Some(vec![]));
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("zz"), None);
        assert_eq!(decode_hex("0x"), None);
    }

    #[test]
    fn only_a_bounded_png_is_accepted() {
        assert!(png_from_hex("89504e470d0a1a0a0000").is_ok());
        let not_png = png_from_hex("474946383961").unwrap_err().message;
        assert!(not_png.contains("not a PNG"), "{not_png}");
        assert!(png_from_hex("89504e470d0a1a").is_err());
        let huge = "0".repeat(MAX_IMAGE_FILE_BYTES * 2 + 2);
        let too_big = png_from_hex(&huge).unwrap_err().message;
        assert!(too_big.contains("limit"), "{too_big}");
    }
}

async fn atomic_write(path: std::path::PathBuf, bytes: Vec<u8>) -> Result<(), AppError> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let parent = path
            .parent()
            .ok_or_else(|| AppError::new("destination has no parent directory"))?;
        let mut temp =
            tempfile::NamedTempFile::new_in(parent).map_err(|e| AppError::new(e.to_string()))?;
        if let Ok(meta) = std::fs::metadata(&path) {
            temp.as_file()
                .set_permissions(meta.permissions())
                .map_err(|e| AppError::new(e.to_string()))?;
        }
        temp.write_all(&bytes)
            .map_err(|e| AppError::new(e.to_string()))?;
        temp.as_file_mut()
            .sync_all()
            .map_err(|e| AppError::new(e.to_string()))?;
        temp.persist(&path)
            .map_err(|e| AppError::new(e.error.to_string()))?;
        #[cfg(unix)]
        std::fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| AppError::new(format!("cannot sync destination directory: {e}")))?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::new(format!("file write task failed: {e}")))?
}

/// Query-history storage: one file per connection under `<app-config>/history/`,
/// encrypted at rest (`vault.rs`: AES-256-GCM, key in the OS keychain). The
/// frontend only ever sees JSON. File-backed (not localStorage) so history
/// survives WebView profile resets; the frontend treats failures as "no history"
/// and never blocks query execution on these.
///
/// **A sealed file is `<stem>.hist`, never the `<stem>.json` earlier versions
/// wrote.** An older Tusk reading a sealed `.json` would take it for a corrupt
/// file, start empty, and overwrite it on its next save — so a downgrade, or the
/// installed release running beside a dev build, would destroy the history. With
/// its own name an older version simply does not see the sealed file and writes a
/// fresh plaintext `.json`; the next load here merges that in and removes it.
fn history_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, AppError> {
    use tauri::Manager;
    Ok(app
        .path()
        .app_config_dir()
        .map_err(|e| AppError::new(e.to_string()))?
        .join("history"))
}

const HISTORY_SEALED_EXT: &str = "hist";
const HISTORY_PLAIN_EXT: &str = "json";

/// The file stems one connection key maps to: the current one (sanitized key plus
/// a stable FNV-1a suffix, so punctuation-heavy keys cannot collide) and, for a
/// short key, the unhashed stem the earliest versions used.
fn history_stems(conn_key: &str) -> Result<Vec<String>, AppError> {
    if conn_key.is_empty() || conn_key.len() > 10_000 {
        return Err(AppError::new("invalid history connection key"));
    }
    let safe = |limit: usize| -> String {
        conn_key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(limit)
            .collect()
    };
    let hash = conn_key
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
    let mut stems = vec![format!("{}-{hash:016x}", safe(80))];
    if conn_key.len() <= 180 {
        stems.push(safe(usize::MAX));
    }
    Ok(stems)
}

/// Every file that can hold a key's history, the authoritative one first: the
/// sealed file of the current stem, then plaintext and legacy leftovers.
fn history_files(
    dir: &std::path::Path,
    conn_key: &str,
) -> Result<Vec<std::path::PathBuf>, AppError> {
    let stems = history_stems(conn_key)?;
    let mut files = Vec::with_capacity(stems.len() * 2);
    for ext in [HISTORY_SEALED_EXT, HISTORY_PLAIN_EXT] {
        for stem in &stems {
            files.push(dir.join(format!("{stem}.{ext}")));
        }
    }
    // [current.hist, legacy.hist, current.json, legacy.json] → sealed files first,
    // and within each kind the current stem first.
    Ok(files)
}

/// Serializes every read-modify-write of a history file, so the startup pass that
/// seals old plaintext files cannot overwrite a save that landed in between.
static HISTORY_IO: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A history failure worth seeing in a diagnostics report. The reason is logged
/// only as a fixed word: error text can quote paths.
fn history_note(what: &str) {
    let mut fields = serde_json::Map::new();
    fields.insert("what".into(), what.into());
    diag::event("history", fields);
}

/// Read a history file as JSON text plus whether it was encrypted on disk.
async fn read_history_file(
    path: &std::path::Path,
    label: &str,
) -> Result<(String, bool), AppError> {
    let text = read_utf8_bounded(path, vault::sealed_len(MAX_HISTORY_BYTES), label).await?;
    if !vault::is_sealed(&text) {
        if text.len() > MAX_HISTORY_BYTES {
            return Err(AppError::new(format!(
                "{label} exceeds the {MAX_HISTORY_BYTES}-byte limit"
            )));
        }
        return Ok((text, false));
    }
    let plain = tokio::task::spawn_blocking(move || {
        let key = vault::key()?;
        vault::open(&key, &text)
    })
    .await
    .map_err(|e| AppError::new(format!("history task failed: {e}")))??;
    let json = String::from_utf8(plain)
        .map_err(|_| AppError::new(format!("{label} is not valid UTF-8")))?;
    Ok((json, true))
}

/// Encrypt and durably replace a history file. Never falls back to plaintext: with
/// no keychain this fails and the frontend keeps the session's history in memory.
async fn write_history_file(path: std::path::PathBuf, json: &str) -> Result<(), AppError> {
    let plain = json.as_bytes().to_vec();
    let sealed = tokio::task::spawn_blocking(move || {
        let key = vault::key()?;
        vault::seal(&key, &plain)
    })
    .await
    .map_err(|e| AppError::new(format!("history task failed: {e}")))??;
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| AppError::new(e.to_string()))?;
    }
    atomic_write(path, sealed.into_bytes()).await
}

fn validate_history_json(json: &str) -> Result<(), AppError> {
    let parsed: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| AppError::new(format!("history is not valid JSON: {e}")))?;
    if !parsed.is_array() {
        return Err(AppError::new("history must be a JSON array"));
    }
    Ok(())
}

/// Join history arrays into one, newest first. The first part wins a duplicate
/// `id`; entries are ordered by `ts`, and the oldest are dropped until the result
/// fits the size limit. One part is returned exactly as it was.
fn merge_history(parts: &[String]) -> Result<String, AppError> {
    if let [only] = parts {
        return Ok(only.clone());
    }
    let mut seen = std::collections::HashSet::new();
    let mut entries: Vec<serde_json::Value> = Vec::new();
    for part in parts {
        let parsed: Vec<serde_json::Value> = serde_json::from_str(part)
            .map_err(|e| AppError::new(format!("history is not valid JSON: {e}")))?;
        for entry in parsed {
            let fresh = match entry.get("id").and_then(|id| id.as_str()) {
                Some(id) => seen.insert(id.to_string()),
                None => true,
            };
            if fresh {
                entries.push(entry);
            }
        }
    }
    let ts = |entry: &serde_json::Value| entry.get("ts").and_then(|t| t.as_f64()).unwrap_or(0.0);
    entries.sort_by(|a, b| ts(b).total_cmp(&ts(a)));
    loop {
        let json = serde_json::to_string(&entries)
            .map_err(|e| AppError::new(format!("history could not be written: {e}")))?;
        if json.len() <= MAX_HISTORY_BYTES || entries.is_empty() {
            return Ok(json);
        }
        // Rare (two near-limit files): drop the oldest tenth and try again.
        let keep = entries.len() - entries.len().div_ceil(10);
        entries.truncate(keep);
    }
}

/// Read one key's history from every file that can hold it and fold the result
/// into the sealed file: a plaintext file (written by an earlier version, or by one
/// running beside this one) is merged in and then removed. Returns the JSON and the
/// files it was read from. Call with `HISTORY_IO` held.
///
/// A sealed file that cannot be opened is an error and nothing is touched. When the
/// merged result cannot be sealed (no keychain) the plaintext files stay where they
/// are and the history still loads.
async fn load_history_in(
    dir: &std::path::Path,
    conn_key: &str,
) -> Result<(String, Vec<std::path::PathBuf>), AppError> {
    let files = history_files(dir, conn_key)?;
    let mut parts = Vec::new();
    let mut read = Vec::new();
    let mut plaintext = false;
    for path in &files {
        if !tokio::fs::try_exists(path).await.unwrap_or(false) {
            continue;
        }
        let sealed_name = path
            .extension()
            .is_some_and(|ext| ext == HISTORY_SEALED_EXT);
        match read_history_file(path, "history file").await {
            Ok((json, _)) if validate_history_json(&json).is_ok() => {
                plaintext |= !sealed_name;
                parts.push(json);
                read.push(path.clone());
            }
            // A sealed file is the record: never carry on past one that will not open.
            Ok(_) | Err(_) if !sealed_name => continue,
            Ok(_) => return Err(AppError::new("history file is not a JSON array")),
            Err(error) => return Err(error),
        }
    }
    if parts.is_empty() {
        return Ok(("[]".into(), read));
    }
    let json = merge_history(&parts)?;
    let primary = &files[0];
    if plaintext || read.first() != Some(primary) || read.len() > 1 {
        match write_history_file(primary.clone(), &json).await {
            Ok(()) => {
                for path in read.iter().filter(|path| *path != primary) {
                    let _ = tokio::fs::remove_file(path).await;
                }
            }
            Err(_) => history_note("seal_on_load_failed"),
        }
    }
    Ok((json, read))
}

#[tauri::command]
async fn load_history(app: tauri::AppHandle, conn_key: String) -> Result<String, AppError> {
    let dir = history_dir(&app)?;
    let _io = HISTORY_IO.lock().await;
    Ok(load_history_in(&dir, &conn_key).await?.0)
}

async fn save_history_in(
    dir: &std::path::Path,
    conn_key: &str,
    json: &str,
) -> Result<(), AppError> {
    if json.len() > MAX_HISTORY_BYTES {
        return Err(AppError::new(format!(
            "history exceeds the {MAX_HISTORY_BYTES}-byte limit"
        )));
    }
    validate_history_json(json)?;
    let primary = history_files(dir, conn_key)?.swap_remove(0);
    write_history_file(primary, json).await
}

#[tauri::command]
async fn save_history(
    app: tauri::AppHandle,
    conn_key: String,
    json: String,
) -> Result<(), AppError> {
    let dir = history_dir(&app)?;
    let _io = HISTORY_IO.lock().await;
    let saved = save_history_in(&dir, &conn_key, &json).await;
    if saved.is_err() {
        history_note("save_failed");
    }
    saved
}

async fn migrate_history_in(
    dir: &std::path::Path,
    from_key: &str,
    to_key: &str,
) -> Result<String, AppError> {
    // New-key state is authoritative, including an intentionally cleared `[]`.
    let (target, target_files) = load_history_in(dir, to_key).await?;
    if !target_files.is_empty() {
        return Ok(target);
    }
    let (json, sources) = load_history_in(dir, from_key).await?;
    if sources.is_empty() {
        return Ok("[]".into());
    }
    save_history_in(dir, to_key, &json).await?;
    // Delete only after the new file is durable. Failure leaves a harmless
    // duplicate; target existence prevents future resurrection. `load_history_in`
    // may already have folded the sources into the old key's sealed file.
    for path in history_files(dir, from_key)? {
        let _ = tokio::fs::remove_file(path).await;
    }
    Ok(json)
}

#[tauri::command]
async fn migrate_history(
    app: tauri::AppHandle,
    from_key: String,
    to_key: String,
) -> Result<String, AppError> {
    let dir = history_dir(&app)?;
    let _io = HISTORY_IO.lock().await;
    migrate_history_in(&dir, &from_key, &to_key).await
}

/// Seal every plaintext history file left by an earlier version: `X.json` is
/// merged into `X.hist` and removed. Runs once at startup in the background; the
/// files of connections that are never reopened would otherwise stay readable
/// forever. Stops at the first failure to seal (no keychain).
async fn seal_legacy_history(dir: std::path::PathBuf) {
    const MAX_FILES: usize = 10_000;
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    let mut paths = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let regular = entry.file_type().await.is_ok_and(|kind| kind.is_file());
        if regular && path.extension().is_some_and(|ext| ext == HISTORY_PLAIN_EXT) {
            paths.push(path);
            if paths.len() >= MAX_FILES {
                break;
            }
        }
    }
    let mut sealed = 0u32;
    for plain in paths {
        let _io = HISTORY_IO.lock().await;
        let Ok((json, false)) = read_history_file(&plain, "history file").await else {
            continue;
        };
        // Only what Tusk itself would have written; anything else is left alone.
        if validate_history_json(&json).is_err() {
            continue;
        }
        let target = plain.with_extension(HISTORY_SEALED_EXT);
        let mut parts = Vec::new();
        if tokio::fs::try_exists(&target).await.unwrap_or(false) {
            match read_history_file(&target, "history file").await {
                Ok((existing, _)) if validate_history_json(&existing).is_ok() => {
                    parts.push(existing)
                }
                // An unreadable sealed sibling: leave both files exactly as they are.
                _ => continue,
            }
        }
        parts.push(json);
        let Ok(merged) = merge_history(&parts) else {
            continue;
        };
        if write_history_file(target, &merged).await.is_err() {
            history_note("seal_at_startup_failed");
            break;
        }
        let _ = tokio::fs::remove_file(&plain).await;
        sealed += 1;
    }
    if sealed > 0 {
        let mut fields = serde_json::Map::new();
        fields.insert("what".into(), "sealed_at_startup".into());
        fields.insert("files".into(), sealed.into());
        diag::event("history", fields);
    }
}

#[cfg(test)]
mod history_file_tests {
    use super::*;

    fn entry(id: &str, ts: u64, sql: &str) -> String {
        format!(
            r#"{{"id":"{id}","sql":"{sql}","ts":{ts},"durationMs":2,"status":"ok","rows":null,"error":null,"schema":null}}"#
        )
    }
    fn ids(json: &str) -> Vec<String> {
        serde_json::from_str::<Vec<serde_json::Value>>(json)
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_string())
            .collect()
    }
    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn history_is_saved_sealed_under_its_own_name_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let json = format!("[{}]", entry("1", 1, "ALTER ROLE app PASSWORD 'hunter2'"));
        save_history_in(dir.path(), "profile:abc", &json)
            .await
            .unwrap();
        let files = names(dir.path());
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].ends_with(".hist"), "{files:?}");
        let on_disk = std::fs::read_to_string(dir.path().join(&files[0])).unwrap();
        assert!(vault::is_sealed(&on_disk));
        assert!(!on_disk.contains("hunter2") && !on_disk.contains("ALTER"));
        assert_eq!(
            load_history_in(dir.path(), "profile:abc").await.unwrap().0,
            json
        );
        assert_eq!(
            load_history_in(dir.path(), "profile:other")
                .await
                .unwrap()
                .0,
            "[]"
        );

        // A sealed file that will not open is an error, never a silent empty history.
        std::fs::write(dir.path().join(&files[0]), format!("{}AAAA", vault::MARKER)).unwrap();
        assert!(load_history_in(dir.path(), "profile:abc").await.is_err());
        assert!(save_history_in(dir.path(), "k", "{}").await.is_err());
        assert!(save_history_in(dir.path(), "", "[]").await.is_err());
    }

    #[tokio::test]
    async fn plaintext_from_another_version_is_merged_in_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let key = "profile:abc";
        let files = history_files(dir.path(), key).unwrap();
        // An earlier version left plaintext under the current stem.
        std::fs::write(&files[2], format!("[{}]", entry("old", 10, "SELECT 1"))).unwrap();
        let (json, _) = load_history_in(dir.path(), key).await.unwrap();
        assert_eq!(ids(&json), ["old"]);
        assert_eq!(names(dir.path()).len(), 1);
        assert!(vault::is_sealed(
            &std::fs::read_to_string(&files[0]).unwrap()
        ));

        // An older version running beside this one cannot see the sealed file and
        // writes a fresh plaintext one: nothing is lost, the two are joined.
        std::fs::write(
            &files[2],
            format!(
                "[{},{}]",
                entry("newer", 30, "SELECT 3"),
                entry("old", 10, "stale copy")
            ),
        )
        .unwrap();
        let (json, _) = load_history_in(dir.path(), key).await.unwrap();
        assert_eq!(ids(&json), ["newer", "old"]);
        // The sealed copy of a duplicated id wins.
        assert!(json.contains("SELECT 1") && !json.contains("stale copy"));
        assert_eq!(names(dir.path()).len(), 1);

        // The earliest unhashed file name is folded in the same way.
        std::fs::write(&files[3], format!("[{}]", entry("legacy", 20, "SELECT 2"))).unwrap();
        let (json, _) = load_history_in(dir.path(), key).await.unwrap();
        assert_eq!(ids(&json), ["newer", "legacy", "old"]);
        assert_eq!(names(dir.path()).len(), 1);

        // Plaintext that is not a history array is left alone and ignored.
        std::fs::write(&files[2], r#"{"not":"history"}"#).unwrap();
        let (json, _) = load_history_in(dir.path(), key).await.unwrap();
        assert_eq!(ids(&json), ["newer", "legacy", "old"]);
        assert_eq!(
            std::fs::read_to_string(&files[2]).unwrap(),
            r#"{"not":"history"}"#
        );
    }

    #[tokio::test]
    async fn startup_pass_seals_plaintext_and_leaves_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("old-0123.json");
        let foreign = dir.path().join("notes.json");
        let other = dir.path().join("readme.txt");
        let history = format!("[{}]", entry("a", 5, "SELECT secret"));
        std::fs::write(&plain, &history).unwrap();
        std::fs::write(&foreign, r#"{"not":"history"}"#).unwrap();
        std::fs::write(&other, &history).unwrap();

        seal_legacy_history(dir.path().to_path_buf()).await;
        assert_eq!(
            names(dir.path()),
            ["notes.json", "old-0123.hist", "readme.txt"]
        );
        let sealed_path = dir.path().join("old-0123.hist");
        let sealed = std::fs::read_to_string(&sealed_path).unwrap();
        assert!(vault::is_sealed(&sealed) && !sealed.contains("secret"));
        assert_eq!(
            read_history_file(&sealed_path, "history file")
                .await
                .unwrap(),
            (history.clone(), true)
        );
        assert_eq!(
            std::fs::read_to_string(&foreign).unwrap(),
            r#"{"not":"history"}"#
        );

        // A later plaintext sibling is merged into the sealed file, not swapped for it.
        std::fs::write(&plain, format!("[{}]", entry("b", 9, "SELECT 2"))).unwrap();
        seal_legacy_history(dir.path().to_path_buf()).await;
        let (merged, _) = read_history_file(&sealed_path, "history file")
            .await
            .unwrap();
        assert_eq!(ids(&merged), ["b", "a"]);
        assert!(!plain.exists());

        // An unreadable sealed sibling: both files stay exactly as they are.
        std::fs::write(&sealed_path, format!("{}AAAA", vault::MARKER)).unwrap();
        std::fs::write(&plain, &history).unwrap();
        seal_legacy_history(dir.path().to_path_buf()).await;
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), history);
        seal_legacy_history(dir.path().join("missing")).await;
    }

    #[tokio::test]
    async fn migration_keeps_the_new_key_authoritative_and_moves_the_old() {
        let dir = tempfile::tempdir().unwrap();
        let old = format!("[{}]", entry("o", 1, "SELECT 1"));
        save_history_in(dir.path(), "old-key", &old).await.unwrap();
        assert_eq!(
            migrate_history_in(dir.path(), "old-key", "new-key")
                .await
                .unwrap(),
            old
        );
        assert_eq!(load_history_in(dir.path(), "new-key").await.unwrap().0, old);
        assert_eq!(
            load_history_in(dir.path(), "old-key").await.unwrap().0,
            "[]"
        );
        assert_eq!(names(dir.path()).len(), 1);

        // A deliberately cleared new key is not refilled from the old one.
        save_history_in(dir.path(), "new-key", "[]").await.unwrap();
        save_history_in(dir.path(), "old-key", &old).await.unwrap();
        assert_eq!(
            migrate_history_in(dir.path(), "old-key", "new-key")
                .await
                .unwrap(),
            "[]"
        );
        assert_eq!(
            migrate_history_in(dir.path(), "none", "also-none")
                .await
                .unwrap(),
            "[]"
        );
    }

    #[test]
    fn merging_orders_by_time_and_keeps_the_first_copy() {
        let a = format!("[{},{}]", entry("2", 20, "a2"), entry("1", 10, "a1"));
        let b = format!("[{},{}]", entry("3", 30, "b3"), entry("1", 10, "b1"));
        assert_eq!(merge_history(std::slice::from_ref(&a)).unwrap(), a);
        let merged = merge_history(&[a, b]).unwrap();
        assert_eq!(ids(&merged), ["3", "2", "1"]);
        assert!(merged.contains("a1") && !merged.contains("b1"));
        assert!(merge_history(&["[]".into(), "nope".into()]).is_err());
    }
}

// ---------------------------------------------------------------------------
// Diagnostics (diag.rs): a local timing log the user can read or send on.
// ---------------------------------------------------------------------------

/// What Settings → Diagnostics shows before any report is made.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagInfo {
    version: String,
    channel: &'static str,
    os: &'static str,
    arch: &'static str,
    /// Where the log file is, for the user to find it. `None` if it never started.
    log_path: Option<String>,
}

fn diag_info_for(app: &tauri::AppHandle) -> DiagInfo {
    DiagInfo {
        version: app.package_info().version.to_string(),
        channel: distribution_channel(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        log_path: diag::log_path().map(|path| path.display().to_string()),
    }
}

#[tauri::command]
fn diag_info(app: tauri::AppHandle) -> DiagInfo {
    diag_info_for(&app)
}

/// A timing event from the frontend (IPC round trip, time to paint). Bounded and
/// stripped to short plain values by `diag::sanitize`; never fails the caller.
#[tauri::command]
fn diag_event(kind: String, fields: serde_json::Map<String, serde_json::Value>) {
    if let Some((kind, fields)) = diag::sanitize(&kind, &fields) {
        diag::event(&kind, fields);
    }
}

/// The text a user sends when something is slow or odd: a short header (version,
/// platform, open-connection count) and the newest part of the log. `client` is
/// the frontend's own line about its web view, bounded like any other event text.
#[tauri::command]
async fn diag_report(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    client: Option<String>,
) -> Result<String, AppError> {
    let info = diag_info_for(&app);
    let open = lock_sync(&state.conns).len();
    let client: String = client
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    let log = tokio::task::spawn_blocking(|| diag::recent(diag::MAX_REPORT_LOG_BYTES))
        .await
        .map_err(|e| AppError::new(format!("diagnostics task failed: {e}")))?;
    Ok(diag_report_text(
        &info,
        &diag::now_iso(),
        &client,
        open,
        &log,
    ))
}

/// The report a user copies or saves: a plain header, one field per line with no
/// indentation, then the log lines exactly as they were written.
fn diag_report_text(
    info: &DiagInfo,
    generated: &str,
    client: &str,
    open: usize,
    log: &str,
) -> String {
    let header = [
        "Tusk diagnostics report".to_string(),
        format!("generated: {generated}"),
        format!("version: {} ({})", info.version, info.channel),
        format!("platform: {} {}", info.os, info.arch),
        format!(
            "web view: {}",
            if client.is_empty() { "unknown" } else { client }
        ),
        format!("open connections: {open}"),
        "contents: timings, counts and sizes only. No SQL text, no result data, no host, user or database names.".to_string(),
        "--- recent events, oldest first ---".to_string(),
    ];
    let mut text = header.join("\n");
    text.push('\n');
    if log.is_empty() {
        text.push_str("(no events recorded)\n");
    } else {
        text.push_str(log);
    }
    text
}

#[cfg(test)]
mod diag_report_tests {
    use super::*;

    #[test]
    fn the_report_is_one_unindented_field_per_line_then_the_log() {
        let info = DiagInfo {
            version: "0.13.1".into(),
            channel: "direct",
            os: "windows",
            arch: "x86_64",
            log_path: None,
        };
        let log = "{\"kind\":\"start\"}\n{\"kind\":\"connect\"}\n";
        let text = diag_report_text(
            &info,
            "2026-12-09T19:01:05.951Z",
            "Edg/158 | 1200x820 @1x",
            2,
            log,
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Tusk diagnostics report");
        assert_eq!(lines[1], "generated: 2026-12-09T19:01:05.951Z");
        assert_eq!(lines[2], "version: 0.13.1 (direct)");
        assert_eq!(lines[3], "platform: windows x86_64");
        assert_eq!(lines[4], "web view: Edg/158 | 1200x820 @1x");
        assert_eq!(lines[5], "open connections: 2");
        assert_eq!(lines[7], "--- recent events, oldest first ---");
        assert_eq!(
            &lines[8..],
            ["{\"kind\":\"start\"}", "{\"kind\":\"connect\"}"]
        );
        assert!(lines.iter().all(|line| !line.starts_with(' ')), "{text}");

        let empty = diag_report_text(&info, "t", "", 0, "");
        assert!(empty.contains("web view: unknown\n"));
        assert!(empty.ends_with("--- recent events, oldest first ---\n(no events recorded)\n"));
    }
}

// ---------------------------------------------------------------------------
// Slack integration commands (bot lifecycle + config; tokens live in the keychain).
// ---------------------------------------------------------------------------

/// Config + token presence for the settings pane (tokens themselves never returned).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SlackConfigInfo {
    config: slack::config::SlackConfig,
    has_bot_token: bool,
    has_app_token: bool,
}

#[tauri::command]
async fn slack_load_config(app: tauri::AppHandle) -> Result<SlackConfigInfo, AppError> {
    let config = slack::config::load(&app)?;
    let (has_bot_token, has_app_token) = slack::config::has_tokens();
    Ok(SlackConfigInfo {
        config,
        has_bot_token,
        has_app_token,
    })
}

#[tauri::command]
async fn slack_save_config(
    app: tauri::AppHandle,
    config: slack::config::SlackConfig,
    bot_token: Option<String>,
    app_token: Option<String>,
) -> Result<(), AppError> {
    config.validate()?;
    let previous = slack::config::load(&app)?;
    let old_tokens = (slack::config::bot_token(), slack::config::app_token());
    let replace_bot = bot_token.as_ref().is_some_and(|token| !token.is_empty());
    let replace_app = app_token.as_ref().is_some_and(|token| !token.is_empty());
    // A token identifies a Slack workspace. Pass through a credential-free state so a
    // crash can never pair newly supplied workspace credentials with the old config.
    if let Err(e) = slack::config::clear_selected_tokens(replace_bot, replace_app) {
        if let Err(rollback) =
            slack::config::restore_tokens(old_tokens.0.clone(), old_tokens.1.clone())
        {
            return Err(AppError::new(format!(
                "{}; Slack token rollback also failed: {}",
                e.message, rollback.message
            )));
        }
        return Err(e);
    }
    if let Err(e) = slack::config::save(&app, &config) {
        let config_rollback = slack::config::save(&app, &previous);
        let token_rollback =
            slack::config::restore_tokens(old_tokens.0.clone(), old_tokens.1.clone());
        if config_rollback.is_err() || token_rollback.is_err() {
            return Err(AppError::new(format!(
                "{}; Slack rollback also failed: config: {}; tokens: {}",
                e.message,
                config_rollback
                    .err()
                    .map(|error| error.message)
                    .unwrap_or_else(|| "restored".into()),
                token_rollback
                    .err()
                    .map(|error| error.message)
                    .unwrap_or_else(|| "restored".into())
            )));
        }
        return Err(e);
    }
    if let Err(e) = slack::config::save_tokens(bot_token, app_token) {
        let config_rollback = slack::config::save(&app, &previous);
        let token_rollback = slack::config::restore_tokens(old_tokens.0, old_tokens.1);
        if config_rollback.is_err() || token_rollback.is_err() {
            return Err(AppError::new(format!(
                "{}; Slack rollback also failed: config: {}; tokens: {}",
                e.message,
                config_rollback
                    .err()
                    .map(|error| error.message)
                    .unwrap_or_else(|| "restored".into()),
                token_rollback
                    .err()
                    .map(|error| error.message)
                    .unwrap_or_else(|| "restored".into())
            )));
        }
        return Err(e);
    }
    Ok(())
}

#[tauri::command]
async fn slack_clear_tokens(app: tauri::AppHandle) -> Result<(), AppError> {
    slack::stop(&app);
    slack::config::clear_tokens()
}

/// Start the bot bound to ONE Tusk connection. `connectionId` is the workbench's
/// current pick; omitted, the bot binds to whichever connection is active.
#[tauri::command]
async fn slack_start(app: tauri::AppHandle, connection_id: Option<String>) -> Result<(), AppError> {
    slack::start(app, connection_id).await
}

/// Repoint a running bot at another open connection (Settings → Slack).
#[tauri::command]
async fn slack_set_connection(
    app: tauri::AppHandle,
    connection_id: String,
) -> Result<(), AppError> {
    slack::bind_connection(&app, &connection_id)
}

#[tauri::command]
async fn slack_stop(app: tauri::AppHandle) -> Result<(), AppError> {
    slack::stop(&app);
    Ok(())
}

#[tauri::command]
fn slack_status(runtime: tauri::State<'_, slack::SlackRuntime>) -> slack::StatusInfo {
    runtime.status_info()
}

/// Validate both saved tokens without starting the bot: auth.test (bot token) +
/// apps.connections.open (app-level token). Returns the workspace name.
#[tauri::command]
async fn slack_test() -> Result<String, AppError> {
    let bot = slack::config::bot_token().ok_or_else(|| AppError::new("no bot token saved"))?;
    let app_token =
        slack::config::app_token().ok_or_else(|| AppError::new("no app-level token saved"))?;
    let api = slack::api::SlackApi::new(bot);
    let (team, _bot_user) = api.auth_test().await?;
    // Mint (and discard) a socket URL to prove the xapp token + connections:write scope.
    let client = reqwest::Client::new();
    let v: serde_json::Value = client
        .post("https://slack.com/api/apps.connections.open")
        .bearer_auth(&app_token)
        .header("content-type", "application/x-www-form-urlencoded")
        .send()
        .await
        .map_err(|e| AppError::new(e.to_string()))?
        .json()
        .await
        .map_err(|e| AppError::new(e.to_string()))?;
    if v["ok"].as_bool() != Some(true) {
        let err = v["error"].as_str().unwrap_or("unknown error");
        return Err(AppError::new(format!(
            "app-level token check failed: {err} (the xapp token needs the connections:write scope)"
        )));
    }
    Ok(team)
}

/// How this build reaches the user, so the frontend can keep the in-app updater
/// quiet where a package manager owns updates. Flatpak mounts `/.flatpak-info`
/// into every sandbox and nothing else creates that path; everything else
/// (installer, AppImage, .deb/.rpm, dev build) is "direct" and self-updates.
#[tauri::command]
fn distribution_channel() -> &'static str {
    if std::path::Path::new("/.flatpak-info").exists() {
        "flatpak"
    } else {
        "direct"
    }
}

/// Environment tweaks WebKitGTK needs on some Linux machines, applied before the
/// webview exists. WebKitGTK's DMA-BUF renderer paints a blank window under the
/// proprietary NVIDIA driver (tauri-apps/tauri#9394; the Tauri "Linux graphics
/// issues" page). The documented fix is `WEBKIT_DISABLE_DMABUF_RENDERER=1`, which
/// trades the faster render path for a window that paints. It is set only when
/// that driver is loaded (`/proc/driver/nvidia/version` exists for the NVIDIA
/// module and not for nouveau) and only when the user has not set the variable
/// themselves, so an explicit `=0` on the command line still wins. A no-op on
/// every other OS, but compiled everywhere so the Windows/macOS gates type-check
/// it. Must run before any thread exists: `set_var` is not thread-safe.
fn apply_linux_webkit_workarounds() {
    if !cfg!(target_os = "linux") {
        return;
    }
    const VAR: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
    if std::env::var_os(VAR).is_none()
        && std::path::Path::new("/proc/driver/nvidia/version").exists()
    {
        std::env::set_var(VAR, "1");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    apply_linux_webkit_workarounds();

    // Pin the process-wide rustls CryptoProvider: the dep graph carries BOTH ring
    // and aws-lc-rs (tokio-tungstenite's rustls default) — with two providers
    // present rustls has no default and panics when a TLS config is built (the
    // Slack WebSocket). reqwest (`rustls-no-provider`, used by the AI proxy, Slack
    // and the updater) brings no provider of its own and uses this one. Ring also
    // spares Windows CI the CMake+NASM toolchain aws-lc-rs needs.
    let _ = rustls::crypto::ring::default_provider().install_default();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(AppState::default())
        .manage(slack::SlackRuntime::default())
        .manage(ai::AiCancels::default())
        .setup(|app| {
            crash::install(app.handle());
            // Publish the app-config directory to the SSH module before any connect can
            // run, so host-key trust decisions have somewhere to live.
            if let Ok(dir) = tauri::Manager::path(app).app_config_dir() {
                diag::init(dir.join("logs"));
                let mut started = serde_json::Map::new();
                started.insert(
                    "version".into(),
                    app.package_info().version.to_string().into(),
                );
                started.insert("os".into(), std::env::consts::OS.into());
                started.insert("arch".into(), std::env::consts::ARCH.into());
                diag::event("start", started);
                // History written before it was encrypted is sealed in the background.
                tauri::async_runtime::spawn(seal_legacy_history(dir.join("history")));
                ssh::set_trust_dir(dir);
            }
            // Arm the Slack bot when autostart is enabled. It is NOT started here: the
            // bot answers against exactly one connection and none is open this early, so
            // starting now could only produce an unbound bot that later latched onto
            // whichever session appeared first. `arm_autostart` publishes the waiting
            // status; the workbench starts the bot when the BOUND saved connection opens.
            let handle = app.handle().clone();
            if slack::config::load(&handle)
                .map(|c| c.enabled)
                .unwrap_or(false)
            {
                slack::arm_autostart(&handle);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            connect,
            connect_profile,
            disconnect,
            set_active_connection,
            list_profiles,
            save_profile,
            delete_profile,
            ssh_trust_host,
            run_query,
            validate_sql,
            fetch_more,
            list_schema,
            db_tree,
            table_detail,
            sample_rows,
            object_ddl,
            table_relationships,
            schema_relationships,
            list_functions,
            export_to_file,
            export_rows_begin,
            export_rows_append,
            export_rows_finish,
            capabilities,
            distribution_channel,
            transaction_status,
            permissions,
            cancel_operation,
            backup_to_file,
            restore_from_file,
            read_backup_header,
            import::import_preview,
            import::import_from_file,
            export::export_tables,
            read_text_file,
            write_text_file,
            write_image_file,
            load_history,
            save_history,
            migrate_history,
            diag_info,
            diag_event,
            diag_report,
            ai::ai_save_key,
            ai::ai_has_key,
            ai::ai_clear_key,
            ai::ai_chat,
            ai::ai_cancel,
            skills::skills_list,
            skills::skills_save,
            skills::skills_delete,
            skills::skills_export,
            skills::skills_import,
            ai::ai_list_models,
            slack_load_config,
            slack_save_config,
            slack_clear_tokens,
            slack_start,
            slack_set_connection,
            slack_stop,
            slack_status,
            slack_test,
            crash::crash_report_get,
            crash::crash_report_write,
            crash::crash_report_clear,
            monitor::monitor_start,
            monitor::monitor_configure,
            monitor::monitor_stop,
            monitor::monitor_stop_all,
            monitor::monitor_signal
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
