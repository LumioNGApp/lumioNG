use crate::audit::{AuditEntry, AuditError, AuditLog};
use crate::error::AppError;
use mongodb::bson::Document;
use crate::http_proxy_tunnel::HttpProxyTunnelHandle;
use crate::ssh_tunnel::SshTunnelHandle;
use mongodb::Client;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::Mutex;

/// A live connection plus the read-only flag; `tunnel` is `Some` when SSH-tunneled — dropping it closes the tunnel.
pub struct Session {
    pub client: Client,
    pub read_only: bool,
    /// The label the user sees for this connection; carried into audit records and the MCP list.
    pub label: String,
    /// "", "dev", "staging" or "prod" (see the frontend's `Environment`).
    pub environment: String,
    // Closes the SSH tunnel on drop; also asked whether it is down (see `AppState::tunnel_down`).
    pub tunnel: Option<SshTunnelHandle>,
    // Local HTTP CONNECT forwarder when the connection goes through an HTTP proxy; only held: it closes on drop.
    #[allow(dead_code)]
    pub proxy_tunnel: Option<HttpProxyTunnelHandle>,
    // Explicit-encryption handle when the connection has client-side field level encryption on.
    pub csfle: Option<Arc<crate::services::csfle::CsfleHandle>>,
    // Non-decrypting twin of `client` for CSFLE sessions (None: `client` itself is the raw client).
    pub raw_client: Option<Client>,
}

impl Session {
    /// A plain session: no tunnel, no proxy forwarder, no encryption.
    pub fn new(client: Client, read_only: bool, label: String, environment: String) -> Self {
        Session { client, read_only, label, environment, tunnel: None, proxy_tunnel: None, csfle: None, raw_client: None }
    }
}

/// What the audit log and MCP need to know about a live session.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMeta {
    pub label: String,
    pub environment: String,
    pub read_only: bool,
}

tokio::task_local! {
    /// The cancel token of one run or job (see [`with_run_cancel`]).
    static RUN_CANCEL: Arc<AtomicBool>;
}

/// Runs `fut` with its own cancel token: Stop, or a job's Cancel, reaches this run only.
pub async fn with_run_cancel<F: std::future::Future>(cancel: Arc<AtomicBool>, fut: F) -> F::Output {
    RUN_CANCEL.scope(cancel, fut).await
}

/// The token a cancellable operation polls: the enclosing run's, else one nobody sets.
pub fn run_cancel() -> Arc<AtomicBool> {
    RUN_CANCEL.try_with(Arc::clone).unwrap_or_default()
}

#[derive(Default)]
pub struct AppState {
    pub sessions: Mutex<HashMap<String, Session>>,
    /// Newest connect attempt or disconnect of each session id: an older attempt must not land after it.
    attempts: std::sync::Mutex<HashMap<String, u64>>,
    /// Running change streams, keyed by (session, watch id); dropping the sender stops the stream.
    pub watches: Mutex<HashMap<(String, String), tokio::sync::oneshot::Sender<()>>>,
    /// Profiler levels the app raised, so they can be put back (see `services::profiler`).
    pub profiler_holds: crate::services::profiler::ProfilerHolds,
    /// Hash-chained log of write operations (see `crate::audit`).
    pub audit: AuditLog,
    /// Stored compare results and dry-run marks for data sync (see `services::compare`).
    pub compare: crate::services::compare::CompareState,
}

impl AppState {
    /// Registers a fully built session (tunnels and encryption included) in one step, so no reader
    /// ever sees a decrypting session without its raw twin.
    pub async fn insert_session(&self, session_id: String, session: Session) {
        self.sessions.lock().await.insert(session_id, session);
    }

    /// Starts a connect of `session_id`; pass the number to [`Self::finish_connect`].
    pub fn begin_connect(&self, session_id: &str) -> u64 {
        let mut a = self.attempts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = a.entry(session_id.to_string()).or_default();
        *n += 1;
        *n
    }

    /// Registers the session unless it was closed or connected again meanwhile (returns false).
    pub async fn finish_connect(&self, session_id: String, attempt: u64, session: Session) -> bool {
        let mut sessions = self.sessions.lock().await;
        if self.attempts.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&session_id) != Some(&attempt) {
            return false;
        }
        sessions.insert(session_id, session);
        true
    }

    /// The client that never decrypts: ciphertext (BinData 6) comes back as stored. For sessions
    /// without encryption it is the session client itself. Used by MCP, compare/sync and the
    /// encrypted-path lookup, so ciphertext is never turned into plaintext behind the user's back.
    pub async fn raw_client(&self, session_id: &str) -> Result<Client, AppError> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|s| s.raw_client.clone().unwrap_or_else(|| s.client.clone()))
            .ok_or(AppError::NotConnected)
    }

    /// `(client, raw client)` when the session decrypts (CSFLE), else `(client, None)`.
    pub async fn client_pair(&self, session_id: &str) -> Result<(Client, Option<Client>), AppError> {
        self.sessions.lock().await.get(session_id).map(|s| (s.client.clone(), s.raw_client.clone())).ok_or(AppError::NotConnected)
    }

    pub async fn meta(&self, session_id: &str) -> Result<SessionMeta, AppError> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|s| SessionMeta { label: s.label.clone(), environment: s.environment.clone(), read_only: s.read_only })
            .ok_or(AppError::NotConnected)
    }

    /// Updates a live session after the user changed its connection's name, environment or read-only
    /// setting while it is open.
    pub async fn set_meta(&self, session_id: &str, label: String, environment: String, read_only: bool) -> Result<(), AppError> {
        let mut g = self.sessions.lock().await;
        let s = g.get_mut(session_id).ok_or(AppError::NotConnected)?;
        s.label = label;
        s.environment = environment;
        s.read_only = read_only;
        Ok(())
    }

    /// `host:port` of the session's SSH server when its tunnel is currently down (never credentials).
    pub async fn tunnel_down(&self, session_id: &str) -> Option<String> {
        let g = self.sessions.lock().await;
        let t = g.get(session_id)?.tunnel.as_ref()?;
        t.is_down().then(|| t.endpoint())
    }

    pub async fn client(&self, session_id: &str) -> Result<Client, AppError> {
        self.sessions.lock().await.get(session_id).map(|s| s.client.clone()).ok_or(AppError::NotConnected)
    }

    pub async fn read_only(&self, session_id: &str) -> Result<bool, AppError> {
        self.sessions.lock().await.get(session_id).map(|s| s.read_only).ok_or(AppError::NotConnected)
    }

    /// Runs a write and records it in the audit log (one line, success or failure) using the session's
    /// label and environment. `count` pulls the affected-document count out of a success value.
    /// A failure to write the audit line is logged, never allowed to fail the operation.
    pub async fn audited<T, E, Fut>(
        &self,
        session_id: &str,
        source: &str,
        op: &str,
        ns: &str,
        filter: Option<&Document>,
        count: impl FnOnce(&T) -> Option<u64>,
        fut: Fut,
    ) -> Result<T, E>
    where
        Fut: std::future::Future<Output = Result<T, E>>,
        E: AuditError,
    {
        let (label, environment) = match self.meta(session_id).await {
            Ok(m) => (m.label, m.environment),
            Err(_) => (String::new(), String::new()),
        };
        let res = fut.await;
        if !self.audit.in_scope(&environment) {
            return res;
        }
        let entry = AuditEntry::new(source, op, ns).with_session(&label, &environment).with_filter(filter);
        let entry = match &res {
            Ok(v) => entry.with_count(count(v)),
            Err(e) => entry.with_error(&e.audit_summary()),
        };
        if let Err(e) = self.audit.record_async(entry).await {
            tracing::error!("audit log write failed: {e}");
        }
        res
    }

    /// Drops the session (closing its SSH tunnel, if any) and its cancel flag together.
    pub async fn remove_session(&self, session_id: &str) {
        self.begin_connect(session_id);
        self.sessions.lock().await.remove(session_id);
        self.watches.lock().await.retain(|(id, _), _| id != session_id);
        self.compare.forget_session(session_id);
    }

    /// Reject a write command when the session's connection is read-only.
    pub async fn ensure_writable(&self, session_id: &str) -> Result<(), AppError> {
        crate::error::ensure_writable(self.read_only(session_id).await?)
    }

    /// Client fetch + write guard, combined.
    pub async fn writable_client(&self, session_id: &str) -> Result<Client, AppError> {
        let client = self.client(session_id).await?;
        self.ensure_writable(session_id).await?;
        Ok(client)
    }

    /// Closes the SSH tunnel of a session about to be replaced, freeing its local port.
    pub async fn close_tunnel(&self, session_id: &str) {
        if let Some(s) = self.sessions.lock().await.get_mut(session_id) {
            s.tunnel = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lazy(db: &str) -> Client {
        // Clients connect lazily: nothing is contacted until an operation runs.
        futures::executor::block_on(async { Client::with_uri_str(format!("mongodb://127.0.0.1:1/{db}")).await.unwrap() })
    }
    #[tokio::test]
    async fn an_abandoned_connect_never_replaces_a_newer_one() {
        let session = |label: &str| Session::new(lazy("main"), false, label.into(), String::new());
        let state = AppState::default();
        let (old, new) = (state.begin_connect("s"), state.begin_connect("s"));
        assert!(state.finish_connect("s".into(), new, session("new")).await);
        assert!(!state.finish_connect("s".into(), old, session("old")).await);
        assert_eq!(state.meta("s").await.unwrap().label, "new");
        let pending = state.begin_connect("s");
        state.remove_session("s").await;
        assert!(!state.finish_connect("s".into(), pending, session("late")).await, "closed while connecting");
        assert!(state.meta("s").await.is_err());
    }

    fn db_of(c: &Client) -> String {
        c.default_database().unwrap().name().to_string()
    }

    #[tokio::test]
    async fn raw_client_is_the_session_client_unless_the_session_decrypts() {
        let state = AppState::default();
        state.insert_session("plain".into(), Session::new(lazy("main"), false, String::new(), String::new())).await;
        assert_eq!(db_of(&state.raw_client("plain").await.unwrap()), "main");
        assert!(state.client_pair("plain").await.unwrap().1.is_none());

        state.insert_session("enc".into(), Session::new(lazy("decrypting"), false, String::new(), String::new())).await;
        state.sessions.lock().await.get_mut("enc").unwrap().raw_client = Some(lazy("raw"));
        assert_eq!(db_of(&state.client("enc").await.unwrap()), "decrypting");
        assert_eq!(db_of(&state.raw_client("enc").await.unwrap()), "raw");
        let (c, raw) = state.client_pair("enc").await.unwrap();
        assert_eq!((db_of(&c), db_of(&raw.unwrap())), ("decrypting".to_string(), "raw".to_string()));
        assert!(matches!(state.raw_client("missing").await.unwrap_err(), AppError::NotConnected));
    }

    #[tokio::test]
    async fn unknown_session_is_not_connected() {
        let state = AppState::default();
        assert!(matches!(state.client("missing").await.unwrap_err(), AppError::NotConnected));
        assert!(matches!(state.read_only("missing").await.unwrap_err(), AppError::NotConnected));
    }

    #[tokio::test]
    async fn meta_returns_label_and_environment() {
        let state = AppState::default();
        state
            .insert_session("s1".into(), Session::new(Client::with_uri_str("mongodb://localhost").await.unwrap(), true, "Orders".into(), "prod".into()))
            .await;
        let m = state.meta("s1").await.unwrap();
        assert_eq!(m, SessionMeta { label: "Orders".into(), environment: "prod".into(), read_only: true });
        assert!(state.ensure_writable("s1").await.is_err());
        state.set_meta("s1", "Orders 2".into(), "staging".into(), false).await.unwrap();
        assert_eq!(state.meta("s1").await.unwrap().environment, "staging");
        assert!(state.ensure_writable("s1").await.is_ok(), "read-only follows the edited connection");
        state.set_meta("s1", "Orders 2".into(), "staging".into(), true).await.unwrap();
        assert!(state.ensure_writable("s1").await.is_err());
        assert!(matches!(state.meta("nope").await.unwrap_err(), AppError::NotConnected));
        assert!(matches!(state.set_meta("nope", "".into(), "".into(), false).await.unwrap_err(), AppError::NotConnected));
    }

    #[tokio::test]
    async fn audited_write_records_one_line_with_session_meta_and_failures() {
        let dir = std::env::temp_dir().join(format!("lumiong_state_audit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::default();
        state.audit.set_dir(dir.clone());
        state
            .insert_session("s1".into(), Session::new(Client::with_uri_str("mongodb://localhost").await.unwrap(), false, "Orders".into(), "prod".into()))
            .await;
        let filter = mongodb::bson::doc! { "email": "a@b.c" };
        let ok: Result<u64, AppError> = state.audited("s1", "ui", "update_many", "shop.orders", Some(&filter), |n| Some(*n), async { Ok(4) }).await;
        assert_eq!(ok.unwrap(), 4);
        let bad: Result<u64, AppError> =
            state.audited("s1", "ui", "delete_many", "shop.orders", None, |n| Some(*n), async { Err(AppError::Query("boom".into())) }).await;
        assert!(bad.is_err());
        let all = state.audit.query(0, i64::MAX, None).unwrap();
        assert_eq!(all.len(), 2);
        let (fail, success) = (&all[0], &all[1]);
        assert!(success.ok && success.count == Some(4) && success.session_label == "Orders" && success.environment == "prod");
        assert_eq!(success.filter_redacted.as_ref().unwrap()["email"], "<str:5>");
        assert!(!fail.ok && fail.error.as_deref() == Some("Query"), "{:?}", fail.error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ensure_writable_blocks_read_only_session() {
        let state = AppState::default();
        state.insert_session("s1".into(), Session::new(Client::with_uri_str("mongodb://localhost").await.unwrap(), true, "".into(), "".into())).await;
        assert!(state.ensure_writable("s1").await.is_err());
        state.insert_session("s2".into(), Session::new(Client::with_uri_str("mongodb://localhost").await.unwrap(), false, "".into(), "".into())).await;
        assert!(state.ensure_writable("s2").await.is_ok());
    }

    #[tokio::test]
    async fn runs_cancel_separately() {
        let (a, b) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let job_a = with_run_cancel(a.clone(), async { run_cancel() }).await;
        let job_b = with_run_cancel(b, async { run_cancel() }).await;
        a.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(job_a.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!job_b.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_stop_that_came_before_the_run_is_kept() {
        let inside = with_run_cancel(Arc::new(AtomicBool::new(true)), async { run_cancel() }).await;
        assert!(inside.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!run_cancel().load(std::sync::atomic::Ordering::Relaxed), "outside a run: never cancelled");
    }
}
