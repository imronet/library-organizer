use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use tracing::{debug, info, warn};

use crate::security::{constant_time_token_eq, extract_bearer_token};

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

pub fn start_wake_server(
    bind_addr: &str,
    lan_token: String,
    signal: Arc<WakeSignal>,
) -> Result<WakeServerHandle, String> {
    let parsed_addr: SocketAddr = bind_addr
        .parse()
        .map_err(|e| format!("invalid wake_bind_addr '{bind_addr}': {e}"))?;
    if parsed_addr.ip().is_unspecified() {
        return Err(
            "refusing to bind wake server on unspecified address (0.0.0.0 or ::)".to_string(),
        );
    }

    let server = Server::http(parsed_addr)
        .map_err(|e| format!("failed to bind wake server on '{parsed_addr}': {e}"))?;
    let bound_addr = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| "wake server did not expose an IP socket address".to_string())?;
    let server = Arc::new(server);

    info!(addr = %bound_addr, "wake HTTP server listening");

    let server_thread = Arc::clone(&server);
    let signal_thread = Arc::clone(&signal);
    let handle = thread::Builder::new()
        .name("wake-http".to_string())
        .spawn(move || {
            serve_loop(&server_thread, &lan_token, &signal_thread);
        })
        .map_err(|e| format!("failed to spawn wake HTTP server thread: {e}"))?;

    Ok(WakeServerHandle {
        bound_addr,
        server,
        signal,
        thread: Some(handle),
    })
}

fn serve_loop(server: &Server, expected_token: &str, signal: &WakeSignal) {
    loop {
        if signal.is_shutdown() {
            break;
        }
        let request = match server.recv() {
            Ok(req) => req,
            Err(_) => {
                if signal.is_shutdown() {
                    break;
                }
                continue;
            }
        };
        if signal.is_shutdown() {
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
