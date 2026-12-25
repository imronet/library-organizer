use std::collections::VecDeque;
use std::fmt as stdfmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::{Local, TimeZone};
use tracing::field::{Field, Visit};
use tracing::{error, info, Event, Level, Subscriber};
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::Layer;

use crate::config::Config;
use crate::courier::TransferProgress;
use crate::daemon::{sync_pending_with_observer, JobDeliveryEvent, SyncObserver};
use crate::state::{JobStatus, StateDb};
use crate::wake::{
    start_wake_server_resilient, WakeServerStatus, WakeServerSupervisor, WakeSignal,
    DEFAULT_WAKE_BIND_RETRY_INTERVAL,
};

pub const DEFAULT_LOG_RING_CAPACITY: usize = 300;
pub const MAX_HISTORY_ENTRIES: usize = 50;

/// High-level daemon operational state driving tray icons, tooltips, and UI badges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStatus {
    /// Waiting for Tailscale/local interface or offline before Beast is reachable.
    WaitingForNetwork,
    /// Healthy, connected, and resting at 0% CPU.
    Idle,
    /// Automatic polling and /wake triggers paused by the user.
    Paused,
    /// Actively polling, downloading, SHA-256 verifying, or organizing a delivery.
    Syncing,
    /// Last cycle encountered an error (SHA-256 mismatch, 401 unauthorized, or I/O/network error).
    Error,
}

impl DaemonStatus {
    pub fn label_es(self) -> &'static str {
        match self {
            DaemonStatus::WaitingForNetwork => "Esperando red / Tailscale",
            DaemonStatus::Idle => "Activo y en reposo",
            DaemonStatus::Paused => "Pausado",
            DaemonStatus::Syncing => "Sincronizando",
            DaemonStatus::Error => "Error en el ultimo ciclo",
        }
    }
}

/// Connectivity status with The Courier on The Beast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeastConnectionStatus {
    Unknown,
    Connected,
    Unreachable(String),
    AuthRejected(String),
}

impl BeastConnectionStatus {
    pub fn label_es(&self) -> &'static str {
        match self {
            BeastConnectionStatus::Unknown => "Sin verificar",
            BeastConnectionStatus::Connected => "Conectado",
            BeastConnectionStatus::Unreachable(_) => "Sin conexion",
            BeastConnectionStatus::AuthRejected(_) => "Token rechazado (401)",
        }
    }
}

/// Pure deterministic state machine deriving the overall `DaemonStatus`.
pub fn compute_daemon_status(
    paused: bool,
    syncing: bool,
    wake_status: &WakeServerStatus,
    beast_status: &BeastConnectionStatus,
    last_cycle_error: Option<&str>,
) -> DaemonStatus {
    if syncing {
        return DaemonStatus::Syncing;
    }

    if paused {
        return DaemonStatus::Paused;
    }

    if matches!(wake_status, WakeServerStatus::Error(_)) {
        return DaemonStatus::Error;
    }

    if matches!(beast_status, BeastConnectionStatus::AuthRejected(_)) {
        return DaemonStatus::Error;
    }

    if matches!(wake_status, WakeServerStatus::WaitingForNetwork { .. }) {
        return DaemonStatus::WaitingForNetwork;
    }

    if last_cycle_error.is_some() {
        return DaemonStatus::Error;
    }

    if matches!(beast_status, BeastConnectionStatus::Unreachable(_)) {
        return DaemonStatus::WaitingForNetwork;
    }

    DaemonStatus::Idle
}

/// Classifies a sync/HTTP error string into Beast connectivity and stable dedup key.
pub fn classify_sync_error(err: &str) -> (BeastConnectionStatus, String) {
    let lower = err.to_ascii_lowercase();
    if lower.contains("401") || lower.contains("unauthorized") {
        return (
            BeastConnectionStatus::AuthRejected(err.to_string()),
            "auth_401".to_string(),
        );
    }
    if lower.contains("sha-256") || lower.contains("sha256") || lower.contains("size mismatch") {
        return (
            BeastConnectionStatus::Connected,
            format!("integrity:{}", truncate_key(err, 80)),
        );
    }
    if lower.contains("dns")
        || lower.contains("connection refused")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("unreachable")
        || lower.contains("os error 10060")
        || lower.contains("os error 10061")
        || lower.contains("os error 10065")
        || lower.contains("os error 10051")
        || lower.contains("connect")
    {
        return (
            BeastConnectionStatus::Unreachable(err.to_string()),
            "beast_unreachable".to_string(),
        );
    }
    (
        BeastConnectionStatus::Unreachable(err.to_string()),
        format!("sync_error:{}", truncate_key(err, 80)),
    )
}

fn truncate_key(input: &str, max_len: usize) -> String {
    let mut out = String::new();
    for ch in input.chars().take(max_len) {
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Ok,
    ReAcked,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryHistoryEntry {
    pub job_id: String,
    pub title: String,
    pub timestamp: String,
    pub outcome: DeliveryOutcome,
    pub organized_count: usize,
    pub untagged_count: usize,
    pub destination_dir: PathBuf,
    pub error: Option<String>,
}

impl DeliveryHistoryEntry {
    pub fn short_job_id(&self) -> String {
        if self.job_id.len() <= 12 {
            self.job_id.clone()
        } else {
            format!("{}...", &self.job_id[..12])
        }
    }
}

/// Notifications emitted by the daemon runtime for native OS Toast display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationEvent {
    DeliveryCompleted {
        job_id: String,
        title: String,
        organized_count: usize,
        untagged_count: usize,
    },
    PersistentError {
        title: String,
        message: String,
    },
}

/// Deduplicates persistent error notifications so polling does not spam the user.
#[derive(Debug, Default)]
pub struct NotificationGate {
    last_error_key: Option<String>,
}

impl NotificationGate {
    pub fn new() -> Self {
        Self {
            last_error_key: None,
        }
    }

    pub fn on_healthy_cycle(&mut self) {
        self.last_error_key = None;
    }

    pub fn should_notify_error(&mut self, error_key: &str) -> bool {
        if self.last_error_key.as_deref() == Some(error_key) {
            return false;
        }
        self.last_error_key = Some(error_key.to_string());
        true
    }
}

/// Single log line stored in the bounded in-memory ring buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: u64,
    pub timestamp: String,
    pub level: String,
    pub message: String,
}

impl LogEntry {
    pub fn format_line(&self) -> String {
        format!("[{}] [{}] {}", self.timestamp, self.level, self.message)
    }
}

struct LogRingInner {
    capacity: usize,
    next_seq: u64,
    entries: VecDeque<LogEntry>,
}

/// Thread-safe bounded ring buffer in RAM for live GUI logs.
pub struct LogRingBuffer {
    inner: Mutex<LogRingInner>,
}

impl LogRingBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            inner: Mutex::new(LogRingInner {
                capacity: cap,
                next_seq: 1,
                entries: VecDeque::with_capacity(cap),
            }),
        }
    }

    pub fn push(&self, level: impl Into<String>, message: impl Into<String>) {
        let ts = Local::now().format("%H:%M:%S").to_string();
        self.push_with_timestamp(ts, level, message);
    }

    pub fn push_with_timestamp(
        &self,
        timestamp: impl Into<String>,
        level: impl Into<String>,
        message: impl Into<String>,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.entries.len() >= guard.capacity {
            guard.entries.pop_front();
        }
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        guard.entries.push_back(LogEntry {
            seq,
            timestamp: timestamp.into(),
            level: level.into(),
            message: message.into(),
        });
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.iter().cloned().collect()
    }

    pub fn format_plain_text(&self) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::new();
        for (idx, entry) in guard.entries.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(&entry.format_line());
        }
        out
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).capacity
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.clear();
    }
}

struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

impl MessageVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: Vec::new(),
        }
    }

    fn finish(self) -> String {
        if self.fields.is_empty() {
            self.message
        } else if self.message.is_empty() {
            self.fields.join(" ")
        } else {
            format!("{} | {}", self.message, self.fields.join(" "))
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn stdfmt::Debug) {
        let name = field.name();
        if name == "lan_token" || name == "token" || name == "authorization" {
            self.fields.push(format!("{name}=[redacted]"));
            return;
        }
        if name == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push(format!("{name}={value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let name = field.name();
        if name == "lan_token" || name == "token" || name == "authorization" {
            self.fields.push(format!("{name}=[redacted]"));
            return;
        }
        if name == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push(format!("{name}={value}"));
        }
    }
}

/// `tracing_subscriber::Layer` forwarding log events into `LogRingBuffer` and notifying UI repaint.
pub struct RingBufferLayer {
    buffer: Arc<LogRingBuffer>,
    on_log: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RingBufferLayer {
    pub fn new(
        buffer: Arc<LogRingBuffer>,
        on_log: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self { buffer, on_log }
    }
}

impl<S: Subscriber> Layer<S> for RingBufferLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        let level = match *event.metadata().level() {
            Level::ERROR => "ERROR",
            Level::WARN => "WARN",
            Level::INFO => "INFO",
            Level::DEBUG => "DEBUG",
            Level::TRACE => "TRACE",
        };
        let mut visitor = MessageVisitor::new();
        event.record(&mut visitor);
        self.buffer.push(level, visitor.finish());
        if let Some(cb) = &self.on_log {
            cb();
        }
    }
}

#[derive(Debug, Clone)]
pub struct DaemonSnapshot {
    pub status: DaemonStatus,
    pub paused: bool,
    pub syncing: bool,
    pub wake_status: WakeServerStatus,
    pub beast_status: BeastConnectionStatus,
    pub active_transfer: Option<TransferProgress>,
    pub last_sync_time: Option<String>,
    pub last_error: Option<String>,
    pub history: Vec<DeliveryHistoryEntry>,
}

impl Default for DaemonSnapshot {
    fn default() -> Self {
        Self {
            status: DaemonStatus::WaitingForNetwork,
            paused: false,
            syncing: false,
            wake_status: WakeServerStatus::Starting,
            beast_status: BeastConnectionStatus::Unknown,
            active_transfer: None,
            last_sync_time: None,
            last_error: None,
            history: Vec::new(),
        }
    }
}

struct SharedState {
    snapshot: DaemonSnapshot,
    history_ring: VecDeque<DeliveryHistoryEntry>,
    notification_gate: NotificationGate,
}

impl SharedState {
    fn recompute_status(&mut self) {
        self.snapshot.status = compute_daemon_status(
            self.snapshot.paused,
            self.snapshot.syncing,
            &self.snapshot.wake_status,
            &self.snapshot.beast_status,
            self.snapshot.last_error.as_deref(),
        );
        self.snapshot.history = self.history_ring.iter().cloned().collect();
    }

    fn push_history(&mut self, entry: DeliveryHistoryEntry) {
        if self.history_ring.len() >= MAX_HISTORY_ENTRIES {
            self.history_ring.pop_back();
        }
        self.history_ring.push_front(entry);
        self.snapshot.history = self.history_ring.iter().cloned().collect();
    }
}

type NotifyCallback = Arc<dyn Fn(NotificationEvent) + Send + Sync>;
type ChangeCallback = Arc<dyn Fn() + Send + Sync>;

/// Live controller bridging the background Rust daemon and the Windows Tray GUI.
pub struct DaemonController {
    config_path: PathBuf,
    config: Arc<RwLock<Config>>,
    signal: Arc<WakeSignal>,
    paused: Arc<AtomicBool>,
    manual_sync_requested: Arc<AtomicBool>,
    state: Arc<Mutex<SharedState>>,
    wake_supervisor: Mutex<Option<WakeServerSupervisor>>,
    worker_handle: Mutex<Option<JoinHandle<()>>>,
    on_change: RwLock<Option<ChangeCallback>>,
    on_notify: RwLock<Option<NotifyCallback>>,
}

impl DaemonController {
    pub fn start(
        config_path: PathBuf,
        initial_config: Config,
        on_change: Option<ChangeCallback>,
        on_notify: Option<NotifyCallback>,
    ) -> Result<Arc<Self>, String> {
        initial_config.validate(true)?;

        let mut initial_history = VecDeque::new();
        if let Ok(db) = StateDb::open(&initial_config.state_db_path) {
            if let Ok(rows) = db.list_recent_jobs(MAX_HISTORY_ENTRIES) {
                for row in rows {
                    let ts = Local
                        .timestamp_opt(row.updated_at, 0)
                        .single()
                        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| "-".to_string());
                    let title = format_counts_label(&[], row.organized_count, row.untagged_count);
                    let outcome = match row.status {
                        JobStatus::Acked | JobStatus::Organized => DeliveryOutcome::Ok,
                    };
                    initial_history.push_back(DeliveryHistoryEntry {
                        job_id: row.job_id,
                        title,
                        timestamp: ts,
                        outcome,
                        organized_count: row.organized_count,
                        untagged_count: row.untagged_count,
                        destination_dir: initial_config.organized_dir.clone(),
                        error: None,
                    });
                }
            }
        }

        let mut shared = SharedState {
            snapshot: DaemonSnapshot::default(),
            history_ring: initial_history,
            notification_gate: NotificationGate::new(),
        };
        shared.recompute_status();

        let controller = Arc::new(Self {
            config_path,
            config: Arc::new(RwLock::new(initial_config.clone())),
            signal: Arc::new(WakeSignal::new()),
            paused: Arc::new(AtomicBool::new(false)),
            manual_sync_requested: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(shared)),
            wake_supervisor: Mutex::new(None),
            worker_handle: Mutex::new(None),
            on_change: RwLock::new(on_change),
            on_notify: RwLock::new(on_notify),
        });

        controller.start_or_restart_wake_server(&initial_config)?;
        controller.spawn_worker()?;

        Ok(controller)
    }

    pub fn set_callbacks(
        &self,
        on_change: Option<ChangeCallback>,
        on_notify: Option<NotifyCallback>,
    ) {
        *self.on_change.write().unwrap_or_else(|e| e.into_inner()) = on_change;
        *self.on_notify.write().unwrap_or_else(|e| e.into_inner()) = on_notify;
    }

    pub fn config_path(&self) -> &PathBuf {
        &self.config_path
    }

    pub fn current_config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn snapshot(&self) -> DaemonSnapshot {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.snapshot.paused = paused;
            guard.recompute_status();
        }
        if paused {
            info!("automatic synchronization paused by user");
        } else {
            info!("automatic synchronization resumed by user");
            self.signal.notify_wake();
        }
        self.fire_change();
    }

    pub fn toggle_paused(&self) -> bool {
        let next = !self.is_paused();
        self.set_paused(next);
        next
    }

    pub fn sync_now(&self) {
        info!("manual sync requested by user");
        self.manual_sync_requested.store(true, Ordering::Release);
        self.signal.notify_wake();
    }

    /// Reloads `config.toml` from disk without exposing secrets; restarts the wake server
    /// if `wake_bind_addr` or `lan_token` changed.
    pub fn reload_config(self: &Arc<Self>) -> Result<(), String> {
        let new_cfg = Config::load(&self.config_path)?;
        new_cfg.validate(true)?;

        let old_cfg = self.current_config();
        let wake_changed = old_cfg.wake_bind_addr != new_cfg.wake_bind_addr
            || old_cfg.lan_token != new_cfg.lan_token;

        {
            let mut cfg_guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            *cfg_guard = new_cfg.clone();
        }

        if wake_changed {
            info!(
                bind = %new_cfg.wake_bind_addr,
                "wake server settings changed; restarting wake listener"
            );
            self.start_or_restart_wake_server(&new_cfg)?;
        }

        info!(
            path = %self.config_path.display(),
            poll_interval_secs = new_cfg.poll_interval_secs,
            notifications_enabled = new_cfg.notifications_enabled,
            "reloaded config.toml successfully"
        );

        self.signal.notify_wake();
        self.fire_change();
        Ok(())
    }

    pub fn shutdown(&self) {
        info!("initiating orderly daemon shutdown");
        self.signal.trigger_shutdown();

        if let Some(supervisor) = self
            .wake_supervisor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            supervisor.shutdown();
        }

        if let Some(handle) = self
            .worker_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        info!("daemon stopped cleanly");
    }

    fn start_or_restart_wake_server(self: &Arc<Self>, cfg: &Config) -> Result<(), String> {
        if let Some(old) = self
            .wake_supervisor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            old.shutdown();
        }

        let weak_self = Arc::downgrade(self);
        let supervisor = start_wake_server_resilient(
            &cfg.wake_bind_addr,
            cfg.lan_token.clone(),
            Arc::clone(&self.signal),
            DEFAULT_WAKE_BIND_RETRY_INTERVAL,
            move |wake_status| {
                if let Some(ctrl) = weak_self.upgrade() {
                    let mut notify_event = None;
                    {
                        let mut guard = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let WakeServerStatus::Error(ref msg) = wake_status {
                            if guard.notification_gate.should_notify_error("wake_bind_error") {
                                notify_event = Some(NotificationEvent::PersistentError {
                                    title: "Error en Wake Server".to_string(),
                                    message: msg.clone(),
                                });
                            }
                        }
                        guard.snapshot.wake_status = wake_status;
                        guard.recompute_status();
                    }
                    ctrl.fire_change();
                    if let Some(ev) = notify_event {
                        ctrl.fire_notify(ev);
                    }
                }
            },
        )?;

        *self
            .wake_supervisor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(supervisor);
        Ok(())
    }

    fn spawn_worker(self: &Arc<Self>) -> Result<(), String> {
        let ctrl = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("daemon-sync-worker".to_string())
            .spawn(move || {
                ctrl.worker_loop();
            })
            .map_err(|e| format!("failed to spawn daemon worker thread: {e}"))?;

        *self.worker_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok(())
    }

    fn worker_loop(self: &Arc<Self>) {
        info!("daemon worker started");

        loop {
            if self.signal.is_shutdown() {
                break;
            }

            let cfg = self.current_config();
            let manual = self.manual_sync_requested.swap(false, Ordering::AcqRel);
            let is_paused = self.paused.load(Ordering::Acquire);

            if !is_paused || manual {
                self.run_single_cycle(&cfg);
            }

            let poll_interval = Duration::from_secs(cfg.poll_interval_secs);
            if !self.signal.wait_or_timeout(poll_interval) {
                break;
            }
        }

        info!("daemon worker exited");
    }

    fn run_single_cycle(self: &Arc<Self>, cfg: &Config) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.snapshot.syncing = true;
            guard.recompute_status();
        }
        self.fire_change();

        let mut observer = ControllerSyncObserver {
            controller: Arc::clone(self),
            notifications_enabled: cfg.notifications_enabled,
            had_job_error: false,
            last_job_error: None,
        };

        let result = sync_pending_with_observer(cfg, &mut observer);
        let now_str = Local::now().format("%H:%M:%S").to_string();

        let mut error_to_notify: Option<NotificationEvent> = None;

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.snapshot.syncing = false;
            guard.snapshot.active_transfer = None;
            guard.snapshot.last_sync_time = Some(now_str);

            match result {
                Ok(report) => {
                    guard.snapshot.beast_status = BeastConnectionStatus::Connected;
                    if report.jobs_failed > 0 || observer.had_job_error {
                        let err_msg = observer.last_job_error.unwrap_or_else(|| {
                            format!("{} entrega(s) fallaron en el ciclo", report.jobs_failed)
                        });
                        let (_, err_key) = classify_sync_error(&err_msg);
                        guard.snapshot.last_error = Some(err_msg.clone());
                        if cfg.notifications_enabled
                            && guard.notification_gate.should_notify_error(&err_key)
                        {
                            error_to_notify = Some(NotificationEvent::PersistentError {
                                title: "Error al procesar entrega".to_string(),
                                message: err_msg,
                            });
                        }
                    } else {
                        guard.snapshot.last_error = None;
                        guard.notification_gate.on_healthy_cycle();
                    }
                }
                Err(err) => {
                    error!(error = %err, "sync cycle encountered an error; will retry on wake or next poll");
                    let (beast_status, err_key) = classify_sync_error(&err);
                    let waiting_for_tailscale = matches!(
                        guard.snapshot.wake_status,
                        WakeServerStatus::WaitingForNetwork { .. }
                    );
                    let is_auth = matches!(beast_status, BeastConnectionStatus::AuthRejected(_));

                    guard.snapshot.beast_status = beast_status;
                    if waiting_for_tailscale && !is_auth {
                        // Do not escalate to red Error while Tailscale is still initializing at logon.
                        guard.snapshot.last_error = None;
                    } else {
                        guard.snapshot.last_error = Some(err.clone());
                        if cfg.notifications_enabled
                            && guard.notification_gate.should_notify_error(&err_key)
                        {
                            let title = if is_auth {
                                "Token rechazado por The Beast (401)"
                            } else {
                                "Sin conexion con The Beast"
                            };
                            error_to_notify = Some(NotificationEvent::PersistentError {
                                title: title.to_string(),
                                message: err,
                            });
                        }
                    }
                }
            }

            guard.recompute_status();
        }

        self.fire_change();
        if let Some(ev) = error_to_notify {
            self.fire_notify(ev);
        }
    }

    fn fire_change(&self) {
        if let Some(cb) = self
            .on_change
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            cb();
        }
    }

    fn fire_notify(&self, event: NotificationEvent) {
        if let Some(cb) = self
            .on_notify
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            cb(event);
        }
    }
}

struct ControllerSyncObserver {
    controller: Arc<DaemonController>,
    notifications_enabled: bool,
    had_job_error: bool,
    last_job_error: Option<String>,
}

impl SyncObserver for ControllerSyncObserver {
    fn on_progress(&mut self, progress: Option<TransferProgress>) {
        {
            let mut guard = self
                .controller
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.snapshot.active_transfer = progress;
        }
        self.controller.fire_change();
    }

    fn on_job_event(&mut self, event: JobDeliveryEvent) {
        let now_str = Local::now().format("%Y-%m-%d %H:%M").to_string();
        let mut notify_event = None;

        match event {
            JobDeliveryEvent::Delivered {
                job_id,
                release_titles,
                organized_count,
                untagged_count,
                destination_dir,
            } => {
                let title = format_counts_label(&release_titles, organized_count, untagged_count);
                let mut guard = self
                    .controller
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.push_history(DeliveryHistoryEntry {
                    job_id: job_id.clone(),
                    title: title.clone(),
                    timestamp: now_str,
                    outcome: DeliveryOutcome::Ok,
                    organized_count,
                    untagged_count,
                    destination_dir,
                    error: None,
                });
                if self.notifications_enabled {
                    notify_event = Some(NotificationEvent::DeliveryCompleted {
                        job_id,
                        title,
                        organized_count,
                        untagged_count,
                    });
                }
            }
            JobDeliveryEvent::ReAcked {
                job_id,
                organized_count,
                untagged_count,
                destination_dir,
            } => {
                let title = format_counts_label(&[], organized_count, untagged_count);
                let mut guard = self
                    .controller
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.push_history(DeliveryHistoryEntry {
                    job_id,
                    title,
                    timestamp: now_str,
                    outcome: DeliveryOutcome::ReAcked,
                    organized_count,
                    untagged_count,
                    destination_dir,
                    error: None,
                });
            }
            JobDeliveryEvent::Failed { job_id, error } => {
                self.had_job_error = true;
                self.last_job_error = Some(error.clone());
                let mut guard = self
                    .controller
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.push_history(DeliveryHistoryEntry {
                    job_id,
                    title: "Error en entrega".to_string(),
                    timestamp: now_str,
                    outcome: DeliveryOutcome::Error,
                    organized_count: 0,
                    untagged_count: 0,
                    destination_dir: self.controller.current_config().organized_dir,
                    error: Some(error),
                });
            }
        }

        self.controller.fire_change();
        if let Some(ev) = notify_event {
            self.controller.fire_notify(ev);
        }
    }
}

pub fn format_counts_label(
    release_titles: &[String],
    organized_count: usize,
    untagged_count: usize,
) -> String {
    let counts = if untagged_count > 0 {
        format!("{organized_count} org, {untagged_count} sin tags")
    } else if organized_count == 1 {
        "1 track".to_string()
    } else {
        format!("{organized_count} tracks")
    };

    if release_titles.is_empty() {
        counts
    } else if release_titles.len() == 1 {
        format!("{} ({counts})", release_titles[0])
    } else {
        format!(
            "{} +{} ({counts})",
            release_titles[0],
            release_titles.len() - 1
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[test]
    fn daemon_state_machine_covers_all_transitions() {
        let addr: SocketAddr = "127.0.0.1:8788".parse().unwrap();
        let listening = WakeServerStatus::Listening(addr);
        let waiting_wake = WakeServerStatus::WaitingForNetwork {
            target: addr,
            attempts: 1,
            last_error: "os error 10049".to_string(),
        };
        let wake_err = WakeServerStatus::Error("port in use".to_string());

        // Syncing always has highest visual priority
        assert_eq!(
            compute_daemon_status(
                true,
                true,
                &waiting_wake,
                &BeastConnectionStatus::Unreachable("down".into()),
                Some("err"),
            ),
            DaemonStatus::Syncing
        );

        // Paused overrides idle/waiting/error when not actively syncing
        assert_eq!(
            compute_daemon_status(
                true,
                false,
                &listening,
                &BeastConnectionStatus::Connected,
                None,
            ),
            DaemonStatus::Paused
        );

        // Wake server WaitingForNetwork -> WaitingForNetwork (Tailscale starting)
        assert_eq!(
            compute_daemon_status(
                false,
                false,
                &waiting_wake,
                &BeastConnectionStatus::Unknown,
                None,
            ),
            DaemonStatus::WaitingForNetwork
        );

        // Auth 401 always escalates to Error even if wake server is waiting
        assert_eq!(
            compute_daemon_status(
                false,
                false,
                &waiting_wake,
                &BeastConnectionStatus::AuthRejected("401".into()),
                Some("401 unauthorized"),
            ),
            DaemonStatus::Error
        );

        // Wake server hard bind error escalates to Error
        assert_eq!(
            compute_daemon_status(
                false,
                false,
                &wake_err,
                &BeastConnectionStatus::Connected,
                None,
            ),
            DaemonStatus::Error
        );

        // Cycle error (e.g. SHA-256 mismatch) -> Error
        assert_eq!(
            compute_daemon_status(
                false,
                false,
                &listening,
                &BeastConnectionStatus::Connected,
                Some("SHA-256 mismatch"),
            ),
            DaemonStatus::Error
        );

        // Beast unreachable without hard error -> WaitingForNetwork
        assert_eq!(
            compute_daemon_status(
                false,
                false,
                &listening,
                &BeastConnectionStatus::Unreachable("timeout".into()),
                None,
            ),
            DaemonStatus::WaitingForNetwork
        );

        // Healthy & listening -> Idle
        assert_eq!(
            compute_daemon_status(
                false,
                false,
                &listening,
                &BeastConnectionStatus::Connected,
                None,
            ),
            DaemonStatus::Idle
        );
    }

    #[test]
    fn log_ring_buffer_evicts_oldest_entries_at_capacity() {
        let ring = LogRingBuffer::new(3);
        assert_eq!(ring.capacity(), 3);
        assert!(ring.is_empty());

        ring.push_with_timestamp("10:00:01", "INFO", "line 1");
        ring.push_with_timestamp("10:00:02", "WARN", "line 2");
        ring.push_with_timestamp("10:00:03", "ERROR", "line 3");
        ring.push_with_timestamp("10:00:04", "INFO", "line 4");

        assert_eq!(ring.len(), 3);
        let items = ring.snapshot();
        assert_eq!(items[0].message, "line 2");
        assert_eq!(items[1].message, "line 3");
        assert_eq!(items[2].message, "line 4");
        assert_eq!(items[0].seq, 2);
        assert_eq!(items[2].seq, 4);

        let exported = ring.format_plain_text();
        assert_eq!(
            exported,
            "[10:00:02] [WARN] line 2\n[10:00:03] [ERROR] line 3\n[10:00:04] [INFO] line 4"
        );
    }

    #[test]
    fn notification_gate_deduplicates_persistent_errors_until_recovery() {
        let mut gate = NotificationGate::new();

        assert!(gate.should_notify_error("auth_401"));
        assert!(!gate.should_notify_error("auth_401"));
        assert!(!gate.should_notify_error("auth_401"));

        // Different error class should still notify
        assert!(gate.should_notify_error("integrity:job-1"));
        assert!(!gate.should_notify_error("integrity:job-1"));

        // After recovery, same error class can notify again
        gate.on_healthy_cycle();
        assert!(gate.should_notify_error("auth_401"));
    }

    #[test]
    fn classifies_401_and_sha256_errors_accurately() {
        let (beast, key) = classify_sync_error("GET http://100.64.0.10:8787/handoff/pending failed: http status: 401");
        assert!(matches!(beast, BeastConnectionStatus::AuthRejected(_)));
        assert_eq!(key, "auth_401");

        let (beast, key) = classify_sync_error("SHA-256 mismatch for 'Album/01.flac'");
        assert!(matches!(beast, BeastConnectionStatus::Connected));
        assert!(key.starts_with("integrity:"));
    }
}
