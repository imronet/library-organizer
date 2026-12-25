use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::tempdir;
use tiny_http::{Header, Method, Response, Server, StatusCode};

use library_organizer::config::Config;
use library_organizer::courier::{AckPayload, JobManifest, ManifestFile, PendingJobEntry, PendingResponse};
use library_organizer::daemon::{run_local_dir_once, sync_pending_once};
use library_organizer::organizer::{
    DEFAULT_ALBUMS_DIR, DEFAULT_EPS_DIR, DEFAULT_SINGLES_DIR, MANIFEST_FILENAME,
};
use library_organizer::runtime::{DaemonController, DaemonStatus, DeliveryOutcome, NotificationEvent};
use library_organizer::security::{constant_time_token_eq, extract_bearer_token, sha256_file};
use library_organizer::wake::{start_wake_server, WakeServerStatus, WakeSignal};

fn build_tagged_flac_bytes(
    artist: &str,
    album: &str,
    date: &str,
    total_tracks: u32,
    pad_byte: u8,
) -> Vec<u8> {
    let mut comments: Vec<(String, String)> = Vec::new();
    if !artist.is_empty() || !album.is_empty() {
        comments.push(("TITLE".to_string(), format!("Track {pad_byte}")));
        if !artist.is_empty() {
            comments.push(("ALBUMARTIST".to_string(), artist.to_string()));
        }
        if !album.is_empty() {
            comments.push(("ALBUM".to_string(), album.to_string()));
        }
        if !date.is_empty() {
            comments.push(("DATE".to_string(), date.to_string()));
        }
        if total_tracks > 0 {
            comments.push(("TRACKTOTAL".to_string(), total_tracks.to_string()));
        }
    }

    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"fLaC");
    let streaminfo_header = if comments.is_empty() { 0x80u8 } else { 0x00u8 };
    bytes.extend_from_slice(&[streaminfo_header, 0x00, 0x00, 0x22]);
    let mut streaminfo = [0u8; 34];
    streaminfo[0] = 0x10;
    streaminfo[2] = 0x10;
    streaminfo[10] = 0x0A;
    streaminfo[11] = 0xC4;
    streaminfo[12] = 0x42;
    streaminfo[13] = 0xF0;
    streaminfo[33] = pad_byte;
    bytes.extend_from_slice(&streaminfo);

    if !comments.is_empty() {
        let mut vc = Vec::new();
        let vendor = b"library-organizer-test";
        vc.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        vc.extend_from_slice(vendor);
        vc.extend_from_slice(&(comments.len() as u32).to_le_bytes());
        for (k, v) in &comments {
            let entry = format!("{k}={v}");
            vc.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            vc.extend_from_slice(entry.as_bytes());
        }
        let vc_len = vc.len() as u32;
        bytes.push(0x80 | 0x04);
        bytes.push(((vc_len >> 16) & 0xFF) as u8);
        bytes.push(((vc_len >> 8) & 0xFF) as u8);
        bytes.push((vc_len & 0xFF) as u8);
        bytes.extend_from_slice(&vc);
    }

    bytes.extend_from_slice(&[0xFF, 0xF8, 0x00, pad_byte]);
    bytes
}

fn sha256_bytes(data: &[u8]) -> String {
    let tmp = tempdir().unwrap();
    let p = tmp.path().join("hash.bin");
    fs::write(&p, data).unwrap();
    sha256_file(&p).unwrap()
}

struct MockCourierState {
    expected_token: String,
    pending_jobs: Mutex<Vec<serde_json::Value>>,
    manifests: Mutex<HashMap<String, JobManifest>>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    acks: Mutex<Vec<AckPayload>>,
    file_downloads: AtomicUsize,
}

struct MockCourierServer {
    base_url: String,
    state: Arc<MockCourierState>,
    shutdown: Arc<AtomicBool>,
    server: Arc<Server>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockCourierServer {
    fn start(expected_token: &str) -> Self {
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let base_url = format!("http://{addr}");

        let state = Arc::new(MockCourierState {
            expected_token: expected_token.to_string(),
            pending_jobs: Mutex::new(Vec::new()),
            manifests: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            acks: Mutex::new(Vec::new()),
            file_downloads: AtomicUsize::new(0),
        });
        let shutdown = Arc::new(AtomicBool::new(false));

        let srv_clone = Arc::clone(&server);
        let state_clone = Arc::clone(&state);
        let shut_clone = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while !shut_clone.load(Ordering::Acquire) {
                let mut req = match srv_clone.recv() {
                    Ok(r) => r,
                    Err(_) => break,
                };
                if shut_clone.load(Ordering::Acquire) {
                    break;
                }

                let auth_ok = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"))
                    .and_then(|h| extract_bearer_token(h.value.as_str()))
                    .map(|t| constant_time_token_eq(t, &state_clone.expected_token))
                    .unwrap_or(false);

                if !auth_ok {
                    let _ = req.respond(
                        Response::from_string(r#"{"error":"unauthorized"}"#)
                            .with_status_code(StatusCode(401)),
                    );
                    continue;
                }

                let url = req.url().to_string();
                let method = req.method().clone();
                let json_header = Header::from_bytes("Content-Type", "application/json").unwrap();

                if method == Method::Get && url == "/handoff/pending" {
                    let jobs = state_clone.pending_jobs.lock().unwrap().clone();
                    let body = serde_json::to_string(&serde_json::json!({ "jobs": jobs })).unwrap();
                    let _ = req.respond(
                        Response::from_string(body)
                            .with_status_code(StatusCode(200))
                            .with_header(json_header),
                    );
                } else if method == Method::Get
                    && url.starts_with("/handoff/jobs/")
                    && url.ends_with("/manifest")
                {
                    let trimmed = url
                        .trim_start_matches("/handoff/jobs/")
                        .trim_end_matches("/manifest");
                    let manifest_opt = state_clone.manifests.lock().unwrap().get(trimmed).cloned();
                    match manifest_opt {
                        Some(m) => {
                            let body = serde_json::to_string(&m).unwrap();
                            let _ = req.respond(
                                Response::from_string(body)
                                    .with_status_code(StatusCode(200))
                                    .with_header(json_header),
                            );
                        }
                        None => {
                            let _ = req.respond(
                                Response::from_string(r#"{"error":"not_found"}"#)
                                    .with_status_code(StatusCode(404)),
                            );
                        }
                    }
                } else if method == Method::Get && url.contains("/files/") {
                    let rest = url.trim_start_matches("/handoff/jobs/");
                    state_clone.file_downloads.fetch_add(1, Ordering::AcqRel);
                    let data_opt = state_clone.files.lock().unwrap().get(rest).cloned();
                    match data_opt {
                        Some(bytes) => {
                            let _ = req.respond(
                                Response::from_data(bytes).with_status_code(StatusCode(200)),
                            );
                        }
                        None => {
                            let _ = req.respond(
                                Response::from_string(r#"{"error":"file_not_found"}"#)
                                    .with_status_code(StatusCode(404)),
                            );
                        }
                    }
                } else if method == Method::Post
                    && url.starts_with("/handoff/jobs/")
                    && url.ends_with("/ack")
                {
                    let mut body = String::new();
                    let _ = req.as_reader().read_to_string(&mut body);
                    let ack: AckPayload = serde_json::from_str(&body).unwrap();
                    state_clone.acks.lock().unwrap().push(ack);
                    let _ = req.respond(
                        Response::from_string(r#"{"status":"ok"}"#)
                            .with_status_code(StatusCode(200))
                            .with_header(json_header),
                    );
                } else {
                    let _ = req.respond(
                        Response::from_string(r#"{"error":"not_found"}"#)
                            .with_status_code(StatusCode(404)),
                    );
                }
            }
        });

        Self {
            base_url,
            state,
            shutdown,
            server,
            handle: Some(handle),
        }
    }
}

impl Drop for MockCourierServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.server.unblock();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn make_test_config(root: &std::path::Path, base_url: &str, token: &str) -> Config {
    Config {
        beast_base_url: base_url.to_string(),
        lan_token: token.to_string(),
        wake_bind_addr: "127.0.0.1:0".to_string(),
        staging_dir: root.join("_Staging"),
        organized_dir: root.join("Organizada"),
        untagged_dir: root.join("Sin tags"),
        state_db_path: root.join("_State").join("state.db"),
        poll_interval_secs: 300,
        http_timeout_secs: 15,
        log_dir: None,
        albums_dir_name: DEFAULT_ALBUMS_DIR.to_string(),
        singles_dir_name: DEFAULT_SINGLES_DIR.to_string(),
        eps_dir_name: DEFAULT_EPS_DIR.to_string(),
        notifications_enabled: true,
    }
}

#[test]
fn end_to_end_handoff_download_verify_organize_ack_and_idempotency() {
    let token = "integration-test-secret-token";
    let mock = MockCourierServer::start(token);
    let workdir = tempdir().unwrap();
    let cfg = make_test_config(workdir.path(), &mock.base_url, token);

    let track1 = build_tagged_flac_bytes("Bonobo", "Kora EP", "2024", 4, 1);
    let track2 = build_tagged_flac_bytes("Bonobo", "Kora EP", "2024", 4, 2);
    let untagged_track = build_tagged_flac_bytes("", "", "", 0, 3);
    let cover_bytes = b"fake-jpeg-cover-art-bytes".to_vec();

    let job_id = "job-2024-001";
    let manifest = JobManifest {
        schema_version: 1,
        job_id: job_id.to_string(),
        created_at: "2024-11-01T10:00:00Z".to_string(),
        files: vec![
            ManifestFile {
                rel_path: "Kora EP/00_broken.flac".to_string(),
                size_bytes: untagged_track.len() as u64,
                sha256: sha256_bytes(&untagged_track),
            },
            ManifestFile {
                rel_path: "Kora EP/01_intro.flac".to_string(),
                size_bytes: track1.len() as u64,
                sha256: sha256_bytes(&track1),
            },
            ManifestFile {
                rel_path: "Kora EP/02_outro.flac".to_string(),
                size_bytes: track2.len() as u64,
                sha256: sha256_bytes(&track2),
            },
            ManifestFile {
                rel_path: "Kora EP/cover.jpg".to_string(),
                size_bytes: cover_bytes.len() as u64,
                sha256: sha256_bytes(&cover_bytes),
            },
        ],
    };

    mock.state.pending_jobs.lock().unwrap().push(serde_json::json!({
        "job_id": job_id,
        "status": "pending",
        "created_at": "2026-12-25T14:30:00Z",
        "finished_at": "2026-12-25T14:35:00Z"
    }));
    mock.state
        .manifests
        .lock()
        .unwrap()
        .insert(job_id.to_string(), manifest);
    {
        let mut files = mock.state.files.lock().unwrap();
        files.insert(
            format!("{job_id}/files/Kora%20EP/00_broken.flac"),
            untagged_track,
        );
        files.insert(format!("{job_id}/files/Kora%20EP/01_intro.flac"), track1);
        files.insert(format!("{job_id}/files/Kora%20EP/02_outro.flac"), track2);
        files.insert(format!("{job_id}/files/Kora%20EP/cover.jpg"), cover_bytes);
    }

    // First sync: downloads, verifies SHA-256, organizes, cleans staging, sends ACK.
    let report = sync_pending_once(&cfg).unwrap();
    assert_eq!(report.jobs_processed, 1);
    assert_eq!(report.jobs_failed, 0);
    assert_eq!(report.organized_count, 2);
    assert_eq!(report.untagged_count, 1);

    let expected_dir = cfg
        .organized_dir
        .join("2024")
        .join("Bonobo")
        .join("EPs")
        .join("Kora EP");
    assert!(expected_dir.join("01_intro.flac").exists());
    assert!(expected_dir.join("02_outro.flac").exists());
    assert!(expected_dir.join("cover.jpg").exists());
    assert!(cfg.untagged_dir.join("00_broken.flac").exists());
    assert!(!cfg.untagged_dir.join("cover.jpg").exists());
    assert!(!cfg.staging_dir.join(job_id).exists());

    {
        let acks = mock.state.acks.lock().unwrap();
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0].job_id, job_id);
        assert_eq!(acks[0].organized_count, 2);
        assert_eq!(acks[0].untagged_count, 1);
        assert_eq!(acks[0].status, "delivered");
    }

    let downloads_after_first = mock.state.file_downloads.load(Ordering::Acquire);
    assert_eq!(downloads_after_first, 4);

    // Second sync while Beast still lists the job in /handoff/pending:
    // SQLite idempotency must NOT re-download files and must re-send ACK cleanly.
    let report2 = sync_pending_once(&cfg).unwrap();
    assert_eq!(report2.jobs_processed, 0);
    assert_eq!(report2.jobs_reacked, 1);
    assert_eq!(report2.jobs_failed, 0);
    assert_eq!(
        mock.state.file_downloads.load(Ordering::Acquire),
        downloads_after_first
    );
    assert_eq!(mock.state.acks.lock().unwrap().len(), 2);
}

#[test]
fn sha256_mismatch_aborts_job_and_never_sends_ack() {
    let token = "sha-check-secret";
    let mock = MockCourierServer::start(token);
    let workdir = tempdir().unwrap();
    let cfg = make_test_config(workdir.path(), &mock.base_url, token);

    let track = build_tagged_flac_bytes("Artist", "Album", "2024", 10, 9);
    let mut corrupted = track.clone();
    corrupted[0] ^= 0xFF;

    let job_id = "job-bad-hash";
    let manifest = JobManifest {
        schema_version: 1,
        job_id: job_id.to_string(),
        created_at: "2024-11-01T10:00:00Z".to_string(),
        files: vec![ManifestFile {
            rel_path: "Album/01.flac".to_string(),
            size_bytes: track.len() as u64,
            sha256: sha256_bytes(&track),
        }],
    };

    mock.state.pending_jobs.lock().unwrap().push(serde_json::json!({
        "job_id": job_id,
        "status": "pending",
        "created_at": "2026-12-25T14:30:00Z",
        "finished_at": "2026-12-25T14:35:00Z"
    }));
    mock.state
        .manifests
        .lock()
        .unwrap()
        .insert(job_id.to_string(), manifest);
    mock.state
        .files
        .lock()
        .unwrap()
        .insert(format!("{job_id}/files/Album/01.flac"), corrupted);

    let report = sync_pending_once(&cfg).unwrap();
    assert_eq!(report.jobs_processed, 0);
    assert_eq!(report.jobs_failed, 1);
    assert!(mock.state.acks.lock().unwrap().is_empty());
}

#[test]
fn wake_endpoint_validates_bearer_token_and_wakes_worker_immediately() {
    let token = "wake-secret-token-xyz";
    let signal = Arc::new(WakeSignal::new());
    let server = start_wake_server("127.0.0.1:0", token.to_string(), Arc::clone(&signal)).unwrap();
    let base = format!("http://{}", server.bound_addr);

    let agent = ureq::Agent::new_with_defaults();

    // 1. GET /health -> 200 OK {"status":"ok"}
    let mut health_resp = agent.get(&format!("{base}/health")).call().unwrap();
    assert_eq!(health_resp.status(), 200);
    let health_body = health_resp.body_mut().read_to_string().unwrap();
    assert_eq!(health_body, r#"{"status":"ok"}"#);

    // 2. POST /wake without Authorization -> 401
    let no_auth_err = agent.post(&format!("{base}/wake")).send_empty();
    match no_auth_err {
        Err(ureq::Error::StatusCode(code)) => assert_eq!(code, 401),
        other => panic!("expected 401 for missing token, got {other:?}"),
    }

    // 3. POST /wake with wrong Bearer token -> 401
    let bad_auth_err = agent
        .post(&format!("{base}/wake"))
        .header("Authorization", "Bearer wrong-token")
        .send_empty();
    match bad_auth_err {
        Err(ureq::Error::StatusCode(code)) => assert_eq!(code, 401),
        other => panic!("expected 401 for invalid token, got {other:?}"),
    }

    // 4. POST /wake with valid Bearer token -> 202 Accepted + instant Condvar wakeup
    let wait_signal = Arc::clone(&signal);
    let waiter = thread::spawn(move || {
        let start = Instant::now();
        let continued = wait_signal.wait_or_timeout(Duration::from_secs(30));
        (continued, start.elapsed())
    });

    thread::sleep(Duration::from_millis(50));

    let wake_resp = agent
        .post(&format!("{base}/wake"))
        .header("Authorization", &format!("Bearer {token}"))
        .send_empty()
        .unwrap();
    assert_eq!(wake_resp.status(), 202);

    let (continued, elapsed) = waiter.join().unwrap();
    assert!(continued);
    assert!(
        elapsed < Duration::from_secs(2),
        "worker took too long to wake: {elapsed:?}"
    );

    server.shutdown();
}

#[test]
fn run_once_local_dir_verifies_ready_json_and_organizes() {
    let workdir = tempdir().unwrap();
    let cfg = make_test_config(workdir.path(), "http://127.0.0.1:1", "unused");

    let local_job = workdir.path().join("local_delivery");
    let album_sub = local_job.join("SingleFolder");
    fs::create_dir_all(&album_sub).unwrap();

    let single_bytes = build_tagged_flac_bytes("Four Tet", "Looking at Your Pager", "2022", 1, 7);
    let single_path = album_sub.join("01_pager.flac");
    fs::write(&single_path, &single_bytes).unwrap();

    let manifest = JobManifest {
        schema_version: 1,
        job_id: "local-smoke-001".to_string(),
        created_at: "2024-11-01T12:00:00Z".to_string(),
        files: vec![ManifestFile {
            rel_path: "SingleFolder/01_pager.flac".to_string(),
            size_bytes: single_bytes.len() as u64,
            sha256: sha256_bytes(&single_bytes),
        }],
    };
    fs::write(
        local_job.join(MANIFEST_FILENAME),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let report = run_local_dir_once(&cfg, &local_job).unwrap();
    assert_eq!(report.jobs_processed, 1);
    assert_eq!(report.organized_count, 1);

    let expected: PathBuf = cfg
        .organized_dir
        .join("2022")
        .join("Four Tet")
        .join("Singles")
        .join("Looking at Your Pager")
        .join("01_pager.flac");
    assert!(expected.exists());
}

#[test]
fn daemon_controller_syncs_emits_toast_event_pauses_and_shuts_down_cleanly() {
    let token = "controller-test-secret";
    let mock = MockCourierServer::start(token);
    let workdir = tempdir().unwrap();
    let cfg = make_test_config(workdir.path(), &mock.base_url, token);
    let cfg_path = workdir.path().join("config.toml");

    let track = build_tagged_flac_bytes("Rival Consoles", "Articulation", "2020", 6, 4);
    let job_id = "job-tray-ctrl-01";
    let manifest = JobManifest {
        schema_version: 1,
        job_id: job_id.to_string(),
        created_at: "2024-11-01T15:00:00Z".to_string(),
        files: vec![ManifestFile {
            rel_path: "Articulation/01_track.flac".to_string(),
            size_bytes: track.len() as u64,
            sha256: sha256_bytes(&track),
        }],
    };

    mock.state.pending_jobs.lock().unwrap().push(serde_json::json!({
        "job_id": job_id,
        "status": "pending",
        "created_at": "2026-12-25T14:30:00Z",
        "finished_at": "2026-12-25T14:35:00Z"
    }));
    mock.state
        .manifests
        .lock()
        .unwrap()
        .insert(job_id.to_string(), manifest);
    mock.state
        .files
        .lock()
        .unwrap()
        .insert(format!("{job_id}/files/Articulation/01_track.flac"), track);

    let notifications: Arc<Mutex<Vec<NotificationEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let notifications_clone = Arc::clone(&notifications);

    let controller = DaemonController::start(
        cfg_path,
        cfg,
        None,
        Some(Arc::new(move |ev| {
            notifications_clone.lock().unwrap().push(ev);
        })),
    )
    .unwrap();

    // Wait for initial startup sync to complete and wake server to listen
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = controller.snapshot();
        if snap.status == DaemonStatus::Idle
            && matches!(snap.wake_status, WakeServerStatus::Listening(_))
            && !snap.history.is_empty()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for DaemonController initial sync; snap={snap:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    let snap = controller.snapshot();
    assert_eq!(snap.history[0].job_id, job_id);
    assert_eq!(snap.history[0].outcome, DeliveryOutcome::Ok);
    assert!(snap.history[0].title.contains("Rival Consoles - Articulation"));

    {
        let evs = notifications.lock().unwrap();
        assert_eq!(evs.len(), 1);
        assert!(matches!(
            &evs[0],
            NotificationEvent::DeliveryCompleted {
                job_id: j,
                organized_count: 1,
                ..
            } if j == job_id
        ));
    }

    // Pause / Resume state transitions
    controller.set_paused(true);
    assert_eq!(controller.snapshot().status, DaemonStatus::Paused);
    controller.set_paused(false);
    assert!(!controller.is_paused());

    controller.shutdown();
}

#[test]
fn real_courier_object_pending_and_encoded_ampersand_file_path_over_http() {
    let token = "courier-real-contract-token";
    let mock = MockCourierServer::start(token);
    let workdir = tempdir().unwrap();
    let cfg = make_test_config(workdir.path(), &mock.base_url, token);

    let track = build_tagged_flac_bytes(
        "BARELY ALIVE & Kill the Noise",
        "Answer The Phone - Single",
        "2026",
        1,
        5,
    );
    let job_id = "d9a1c3f0-1234-4567-89ab-cdef01234567";
    let rel_path = "music-test/alac/BARELY ALIVE & Kill the Noise/Answer The Phone - Single/01. Answer The Phone.flac";
    let encoded_rel_path = "music-test/alac/BARELY%20ALIVE%20%26%20Kill%20the%20Noise/Answer%20The%20Phone%20-%20Single/01.%20Answer%20The%20Phone.flac";

    let manifest = JobManifest {
        schema_version: 1,
        job_id: job_id.to_string(),
        created_at: "2026-12-25T14:35:00Z".to_string(),
        files: vec![ManifestFile {
            rel_path: rel_path.to_string(),
            size_bytes: track.len() as u64,
            sha256: sha256_bytes(&track),
        }],
    };

    // Real The Courier /handoff/pending object shape with extra fields
    mock.state.pending_jobs.lock().unwrap().push(serde_json::json!({
        "job_id": job_id,
        "status": "pending",
        "created_at": "2026-12-25T14:30:00Z",
        "finished_at": "2026-12-25T14:35:00Z"
    }));
    mock.state
        .manifests
        .lock()
        .unwrap()
        .insert(job_id.to_string(), manifest);
    mock.state
        .files
        .lock()
        .unwrap()
        .insert(format!("{job_id}/files/{encoded_rel_path}"), track);

    let report = sync_pending_once(&cfg).unwrap();
    assert_eq!(report.jobs_processed, 1);
    assert_eq!(report.jobs_failed, 0);
    assert_eq!(report.organized_count, 1);

    let acks = mock.state.acks.lock().unwrap();
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].job_id, job_id);

    // Also verify legacy string PendingResponse serialization round-trip
    let legacy_json = serde_json::to_string(&PendingResponse {
        jobs: vec![PendingJobEntry::Id(job_id.to_string())],
    })
    .unwrap();
    let parsed_legacy: PendingResponse = serde_json::from_str(&legacy_json).unwrap();
    assert_eq!(parsed_legacy.into_job_ids(), vec![job_id.to_string()]);
}
