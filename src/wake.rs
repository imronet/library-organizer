use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use tracing::{debug, error, info, warn};

use crate::security::{constant_time_token_eq, extract_bearer_token};

pub const DEFAULT_WAKE_BIND_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const WSAEADDRNOTAVAIL: i32 = 10049;
const POSIX_EADDRNOTAVAIL: i32 = 99;

/// Lifecycle state of the local `/wake` and `/health` HTTP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeServerStatus {
    Starting,
    WaitingForNetwork {
        target: SocketAddr,
        attempts: u32,
        last_error: String,
    },
    Listening(SocketAddr),
    Error(String),
    Stopped,
}

/// Lightweight wake/shutdown synchronization primitive backed by Mutex + Condvar.
/// Keeps the worker thread at 0% CPU while idle and wakes immediately on POST /wake.
pub struct WakeSignal {
    pending: Mutex<bool>,
    cvar: Condvar,
    shutdown: AtomicBool,
}

impl WakeSignal {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            cvar: Condvar::new(),
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn notify_wake(&self) {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cvar.notify_one();
    }

    pub fn trigger_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cvar.notify_all();
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Blocks until either `notify_wake()`, `trigger_shutdown()`, or `timeout` elapses.
    /// Returns `true` if the worker should continue, or `false` if shutdown was requested.
    pub fn wait_or_timeout(&self, timeout: Duration) -> bool {
        if self.is_shutdown() {
            return false;
        }
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            *guard = false;
            return !self.is_shutdown();
        }
        let (mut guard, _) = self
            .cvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        *guard = false;
        !self.is_shutdown()
    }
}

impl Default for WakeSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Parses and validates `wake_bind_addr` strictly (fail-closed: never permits 0.0.0.0 or ::).
pub fn parse_and_validate_bind_addr(bind_addr: &str) -> Result<SocketAddr, String> {
    let parsed_addr: SocketAddr = bind_addr
        .parse()
        .map_err(|e| format!("invalid wake_bind_addr '{bind_addr}': {e}"))?;
    if parsed_addr.ip().is_unspecified() {
        return Err(
            "refusing to bind wake server on unspecified address (0.0.0.0 or ::)".to_string(),
        );
    }
    Ok(parsed_addr)
}

/// Returns true when the OS reports that the requested local interface IP is not yet assigned
/// (e.g., Windows WSAEADDRNOTAVAIL / os error 10049 while Tailscale is still starting at logon).
pub fn is_addr_not_available(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::AddrNotAvailable {
        return true;
    }
    matches!(
        err.raw_os_error(),
        Some(WSAEADDRNOTAVAIL) | Some(POSIX_EADDRNOTAVAIL)
    )
}

struct StopSignal {
    stopped: Mutex<bool>,
    cvar: Condvar,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            stopped: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn stop(&self) {
        let mut guard = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cvar.notify_all();
    }

    fn is_stopped(&self) -> bool {
        *self.stopped.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits up to `duration` unless `stop()` is called or `external_shutdown` becomes true.
    /// Returns `true` if still active, `false` if stop/shutdown was requested.
    fn wait_interruptible(&self, duration: Duration, external_shutdown: &AtomicBool) -> bool {
        if self.is_stopped() || external_shutdown.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        if *guard || external_shutdown.load(Ordering::Acquire) {
            return false;
        }
        let (guard, _) = self
            .cvar
            .wait_timeout(guard, duration)
            .unwrap_or_else(|e| e.into_inner());
        !(*guard || external_shutdown.load(Ordering::Acquire))
    }
}

/// Attempts to bind `target` using `binder`, retrying every `retry_interval` ONLY when the error
/// indicates the address is not yet available (such as Tailscale starting at Windows logon).
/// Never falls back to 0.0.0.0 or any other address.
pub fn bind_with_retry<T, B, W, S>(
    target: SocketAddr,
    mut binder: B,
    mut wait_next: W,
    mut on_status: S,
) -> Result<Option<(T, u32)>, String>
where
    B: FnMut(SocketAddr) -> io::Result<T>,
    W: FnMut() -> bool,
    S: FnMut(WakeServerStatus),
{
    if target.ip().is_unspecified() {
        return Err(
            "refusing to bind wake server on unspecified address (0.0.0.0 or ::)".to_string(),
        );
    }

    let mut attempts: u32 = 0;
    loop {
        match binder(target) {
            Ok(listener) => return Ok(Some((listener, attempts))),
            Err(err) if is_addr_not_available(&err) => {
                attempts = attempts.saturating_add(1);
                let err_msg = err.to_string();
                if attempts == 1 || attempts % 12 == 0 {
                    warn!(
                        addr = %target,
                        attempts,
                        error = %err_msg,
                        "wake bind address not yet available (Tailscale/network starting); retrying"
                    );
                }
                on_status(WakeServerStatus::WaitingForNetwork {
                    target,
                    attempts,
                    last_error: err_msg,
                });
                if !wait_next() {
                    on_status(WakeServerStatus::Stopped);
                    return Ok(None);
                }
            }
            Err(err) => {
                let msg = format!("failed to bind wake server on '{target}': {err}");
                error!(addr = %target, error = %err, "non-retryable wake bind failure");
                on_status(WakeServerStatus::Error(msg.clone()));
                return Err(msg);
            }
        }
    }
}

pub struct WakeServerHandle {
    pub bound_addr: SocketAddr,
    server: Arc<Server>,
    signal: Arc<WakeSignal>,
    thread: Option<JoinHandle<()>>,
}

impl WakeServerHandle {
    pub fn shutdown(mut self) {
        self.signal.trigger_shutdown();
        self.server.unblock();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WakeServerHandle {
    fn drop(&mut self) {
        self.signal.trigger_shutdown();
        self.server.unblock();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Starts the `/wake` + `/health` HTTP server synchronously (fails immediately if bind fails).
/// Preserved for existing callers and integration tests.
pub fn start_wake_server(
    bind_addr: &str,
    lan_token: String,
    signal: Arc<WakeSignal>,
) -> Result<WakeServerHandle, String> {
    let parsed_addr = parse_and_validate_bind_addr(bind_addr)?;

    let listener = TcpListener::bind(parsed_addr)
        .map_err(|e| format!("failed to bind wake server on '{parsed_addr}': {e}"))?;
    let bound_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect wake server bound address: {e}"))?;
    let server = Server::from_listener(listener, None)
        .map_err(|e| format!("failed to initialize wake HTTP server on '{bound_addr}': {e}"))?;
    let server = Arc::new(server);

    info!(addr = %bound_addr, "wake HTTP server listening");

    let server_thread = Arc::clone(&server);
    let signal_thread = Arc::clone(&signal);
    let handle = thread::Builder::new()
        .name("wake-http".to_string())
        .spawn(move || {
            serve_loop(&server_thread, &lan_token, &signal_thread, None);
        })
        .map_err(|e| format!("failed to spawn wake HTTP server thread: {e}"))?;

    Ok(WakeServerHandle {
        bound_addr,
        server,
        signal,
        thread: Some(handle),
    })
}

/// Resilient wake server handle that retries `AddrNotAvailable` (WSAEADDRNOTAVAIL / 10049)
/// with gentle backoff without terminating the daemon or falling back to 0.0.0.0.
pub struct WakeServerSupervisor {
    stop: Arc<StopSignal>,
    active_server: Arc<Mutex<Option<Arc<Server>>>>,
    status: Arc<Mutex<WakeServerStatus>>,
    thread: Option<JoinHandle<()>>,
}

impl WakeServerSupervisor {
    pub fn status(&self) -> WakeServerStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.stop();
        if let Some(server) = self
            .active_server
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            server.unblock();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WakeServerSupervisor {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Starts a Tailscale-tolerant `/wake` + `/health` HTTP server supervisor.
/// - Rejects invalid or unspecified (`0.0.0.0` / `::`) bind addresses synchronously (fail-closed).
/// - If binding fails with `AddrNotAvailable` (Windows error 10049), reports
///   `WakeServerStatus::WaitingForNetwork` and retries every `retry_interval` until bound or stopped.
/// - Never falls back to `0.0.0.0`.
pub fn start_wake_server_resilient<F>(
    bind_addr: &str,
    lan_token: String,
    signal: Arc<WakeSignal>,
    retry_interval: Duration,
    on_status: F,
) -> Result<WakeServerSupervisor, String>
where
    F: Fn(WakeServerStatus) + Send + Sync + 'static,
{
    let target_addr = parse_and_validate_bind_addr(bind_addr)?;
    let stop = Arc::new(StopSignal::new());
    let active_server: Arc<Mutex<Option<Arc<Server>>>> = Arc::new(Mutex::new(None));
    let status = Arc::new(Mutex::new(WakeServerStatus::Starting));

    let stop_thread = Arc::clone(&stop);
    let active_server_thread = Arc::clone(&active_server);
    let status_thread = Arc::clone(&status);
    let signal_thread = Arc::clone(&signal);
    let on_status = Arc::new(on_status);

    let report_status = {
        let status_ref = Arc::clone(&status_thread);
        let cb = Arc::clone(&on_status);
        move |next: WakeServerStatus| {
            *status_ref.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
            cb(next);
        }
    };

    let handle = thread::Builder::new()
        .name("wake-http-supervisor".to_string())
        .spawn(move || {
            let bound = bind_with_retry(
                target_addr,
                TcpListener::bind,
                || stop_thread.wait_interruptible(retry_interval, &signal_thread.shutdown),
                &report_status,
            );

            let Some((listener, retry_attempts)) = (match bound {
                Ok(v) => v,
                Err(_) => return,
            }) else {
                return;
            };

            let bound_addr = match listener.local_addr() {
                Ok(addr) => addr,
                Err(err) => {
                    let msg = format!("failed to inspect wake server bound address: {err}");
                    error!(error = %err, "wake server local_addr failed");
                    report_status(WakeServerStatus::Error(msg));
                    return;
                }
            };

            let server = match Server::from_listener(listener, None) {
                Ok(s) => Arc::new(s),
                Err(err) => {
                    let msg = format!("failed to start wake HTTP server on '{bound_addr}': {err}");
                    error!(addr = %bound_addr, error = %err, "tiny_http initialization failed");
                    report_status(WakeServerStatus::Error(msg));
                    return;
                }
            };

            *active_server_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&server));

            info!(
                addr = %bound_addr,
                retry_attempts,
                "wake HTTP server listening"
            );
            report_status(WakeServerStatus::Listening(bound_addr));

            // If we were waiting for Tailscale/network, immediately trigger a sync pass now.
            if retry_attempts > 0 {
                signal_thread.notify_wake();
            }

            serve_loop(&server, &lan_token, &signal_thread, Some(&stop_thread));

            *active_server_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            report_status(WakeServerStatus::Stopped);
        })
        .map_err(|e| format!("failed to spawn wake supervisor thread: {e}"))?;

    Ok(WakeServerSupervisor {
        stop,
        active_server,
        status,
        thread: Some(handle),
    })
}

fn serve_loop(
    server: &Server,
    expected_token: &str,
    signal: &WakeSignal,
    local_stop: Option<&StopSignal>,
) {
    let should_stop = || {
        signal.is_shutdown() || local_stop.map(StopSignal::is_stopped).unwrap_or(false)
    };

    loop {
        if should_stop() {
            break;
        }
        let request = match server.recv() {
            Ok(req) => req,
            Err(_) => {
                if should_stop() {
                    break;
                }
                continue;
            }
        };
        if should_stop() {
            let _ = request.respond(json_response(503, r#"{"status":"shutting_down"}"#));
            break;
        }
        handle_request(request, expected_token, signal);
    }
}

fn handle_request(request: Request, expected_token: &str, signal: &WakeSignal) {
    let raw_url = request.url();
    let path = raw_url.split('?').next().unwrap_or(raw_url);
    let method = request.method().clone();

    match (method, path) {
        (Method::Get, "/health") => {
            let _ = request.respond(json_response(200, r#"{"status":"ok"}"#));
        }
        (Method::Post, "/wake") => {
            let auth_header = request
                .headers()
                .iter()
                .find(|h| h.field.equiv("Authorization"))
                .map(|h| h.value.as_str());

            let authorized = auth_header
                .and_then(extract_bearer_token)
                .map(|token| constant_time_token_eq(token, expected_token))
                .unwrap_or(false);

            if !authorized {
                warn!(remote = ?request.remote_addr(), "rejected unauthorized POST /wake");
                let _ = request.respond(json_response(401, r#"{"error":"unauthorized"}"#));
                return;
            }

            debug!(remote = ?request.remote_addr(), "accepted POST /wake; signaling worker");
            signal.notify_wake();
            let _ = request.respond(json_response(202, r#"{"status":"accepted"}"#));
        }
        (_, "/health" | "/wake") => {
            let _ = request.respond(json_response(405, r#"{"error":"method_not_allowed"}"#));
        }
        _ => {
            let _ = request.respond(json_response(404, r#"{"error":"not_found"}"#));
        }
    }
}

fn json_response(status: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Content-Type", "application/json; charset=utf-8")
        .expect("static Content-Type header must be valid");
    Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_addr_not_available_including_wsaeaddrnotavail_10049() {
        let kind_err = io::Error::new(io::ErrorKind::AddrNotAvailable, "not available");
        assert!(is_addr_not_available(&kind_err));

        let win_err = io::Error::from_raw_os_error(WSAEADDRNOTAVAIL);
        assert!(is_addr_not_available(&win_err));

        let in_use = io::Error::new(io::ErrorKind::AddrInUse, "port busy");
        assert!(!is_addr_not_available(&in_use));
    }

    #[test]
    fn bind_with_retry_waits_for_network_and_never_falls_back_to_wildcard() {
        let target: SocketAddr = "100.64.0.20:8788".parse().unwrap();
        let mut seen_addrs = Vec::new();
        let mut statuses = Vec::new();
        let mut call_count = 0u32;

        let result = bind_with_retry(
            target,
            |addr| {
                seen_addrs.push(addr);
                call_count += 1;
                if call_count <= 2 {
                    Err(io::Error::from_raw_os_error(WSAEADDRNOTAVAIL))
                } else {
                    Ok("bound-ok")
                }
            },
            || true,
            |status| statuses.push(status),
        )
        .unwrap();

        assert_eq!(result, Some(("bound-ok", 2)));
        assert_eq!(seen_addrs, vec![target, target, target]);
        assert!(seen_addrs.iter().all(|a| !a.ip().is_unspecified()));
        assert_eq!(statuses.len(), 2);
        assert!(matches!(
            statuses[0],
            WakeServerStatus::WaitingForNetwork { attempts: 1, .. }
        ));
        assert!(matches!(
            statuses[1],
            WakeServerStatus::WaitingForNetwork { attempts: 2, .. }
        ));
    }

    #[test]
    fn bind_with_retry_fails_fast_on_addr_in_use_and_rejects_wildcard() {
        let wildcard: SocketAddr = "0.0.0.0:8788".parse().unwrap();
        let err = bind_with_retry(
            wildcard,
            |_| Ok(()),
            || true,
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("unspecified"));

        let target: SocketAddr = "127.0.0.1:8788".parse().unwrap();
        let mut attempts = 0u32;
        let mut statuses = Vec::new();
        let err = bind_with_retry(
            target,
            |_| -> io::Result<()> {
                attempts += 1;
                Err(io::Error::new(io::ErrorKind::AddrInUse, "in use"))
            },
            || true,
            |s| statuses.push(s),
        )
        .unwrap_err();

        assert_eq!(attempts, 1);
        assert!(err.contains("in use"));
        assert!(matches!(statuses.last(), Some(WakeServerStatus::Error(_))));
    }

    #[test]
    fn bind_with_retry_exits_cleanly_on_shutdown() {
        let target: SocketAddr = "100.64.0.20:8788".parse().unwrap();
        let mut statuses = Vec::new();
        let res = bind_with_retry(
            target,
            |_| -> io::Result<()> { Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "down")) },
            || false,
            |s| statuses.push(s),
        )
        .unwrap();

        assert!(res.is_none());
        assert!(matches!(statuses.last(), Some(WakeServerStatus::Stopped)));
    }
}
