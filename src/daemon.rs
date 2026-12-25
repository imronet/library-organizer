use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tracing::{error, info, warn};

use crate::config::Config;
use crate::courier::{verify_local_manifest, CourierClient, TransferPhase, TransferProgress};
use crate::organizer::organize_directory;
use crate::security::validate_job_id;
use crate::state::{JobStatus, StateDb};
use crate::wake::{
    start_wake_server_resilient, WakeSignal, DEFAULT_WAKE_BIND_RETRY_INTERVAL,
};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncCycleReport {
    pub jobs_processed: usize,
    pub jobs_reacked: usize,
    pub jobs_failed: usize,
    pub organized_count: usize,
    pub untagged_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobDeliveryEvent {
    Delivered {
        job_id: String,
        release_titles: Vec<String>,
        organized_count: usize,
        untagged_count: usize,
        destination_dir: PathBuf,
    },
    ReAcked {
        job_id: String,
        organized_count: usize,
        untagged_count: usize,
        destination_dir: PathBuf,
    },
    Failed {
        job_id: String,
        error: String,
    },
}

pub trait SyncObserver {
    fn on_progress(&mut self, _progress: Option<TransferProgress>) {}
    fn on_job_event(&mut self, _event: JobDeliveryEvent) {}
}

struct NoopObserver;
impl SyncObserver for NoopObserver {}

/// Runs a single synchronization pass against The Courier:
/// fetches pending jobs, verifies idempotency via SQLite, downloads + SHA-256 validates,
/// organizes files atomically, cleans staging, and sends ACK only after full success.
pub fn sync_pending_once(config: &Config) -> Result<SyncCycleReport, String> {
    let mut noop = NoopObserver;
    sync_pending_with_observer(config, &mut noop)
}

/// Runs a single synchronization pass against The Courier while reporting live transfer progress
/// and per-job delivery outcomes to `observer`.
pub fn sync_pending_with_observer(
    config: &Config,
    observer: &mut dyn SyncObserver,
) -> Result<SyncCycleReport, String> {
    let db = StateDb::open(&config.state_db_path)?;
    let client = CourierClient::new(
        &config.beast_base_url,
        &config.lan_token,
        config.http_timeout_secs,
    );

    let pending_jobs = client.fetch_pending()?;
    let mut report = SyncCycleReport::default();

    if pending_jobs.is_empty() {
        info!("no pending handoff jobs reported by The Courier");
        observer.on_progress(None);
        return Ok(report);
    }

    info!(count = pending_jobs.len(), "found pending handoff jobs");

    for job_id in pending_jobs {
        if let Err(err) = validate_job_id(&job_id) {
            error!(job_id = %job_id, error = %err, "skipping invalid job_id from pending list");
            report.jobs_failed += 1;
            observer.on_job_event(JobDeliveryEvent::Failed {
                job_id,
                error: err,
            });
            continue;
        }

        if let Some(existing) = db.get_job(&job_id)? {
            match existing.status {
                JobStatus::Acked | JobStatus::Organized => {
                    info!(
                        job_id = %job_id,
                        status = ?existing.status,
                        "job already processed locally; re-sending ACK to The Courier"
                    );
                    match client.send_ack(
                        &job_id,
                        existing.organized_count,
                        existing.untagged_count,
                    ) {
                        Ok(()) => {
                            db.record_job(
                                &job_id,
                                JobStatus::Acked,
                                existing.organized_count,
                                existing.untagged_count,
                            )?;
                            report.jobs_reacked += 1;
                            observer.on_job_event(JobDeliveryEvent::ReAcked {
                                job_id,
                                organized_count: existing.organized_count,
                                untagged_count: existing.untagged_count,
                                destination_dir: config.organized_dir.clone(),
                            });
                        }
                        Err(err) => {
                            error!(job_id = %job_id, error = %err, "failed to re-send ACK");
                            report.jobs_failed += 1;
                            observer.on_job_event(JobDeliveryEvent::Failed {
                                job_id,
                                error: err,
                            });
                        }
                    }
                    continue;
                }
            }
        }

        match process_remote_job(config, &client, &db, &job_id, observer) {
            Ok((org, unt, release_titles, destination_dir)) => {
                report.jobs_processed += 1;
                report.organized_count += org;
                report.untagged_count += unt;
                observer.on_job_event(JobDeliveryEvent::Delivered {
                    job_id,
                    release_titles,
                    organized_count: org,
                    untagged_count: unt,
                    destination_dir,
                });
            }
            Err(err) => {
                error!(
                    job_id = %job_id,
                    error = %err,
                    "job processing failed; ACK withheld for retry"
                );
                report.jobs_failed += 1;
                observer.on_job_event(JobDeliveryEvent::Failed {
                    job_id,
                    error: err,
                });
            }
        }
    }

    observer.on_progress(None);
    Ok(report)
}

fn process_remote_job(
    config: &Config,
    client: &CourierClient,
    db: &StateDb,
    job_id: &str,
    observer: &mut dyn SyncObserver,
) -> Result<(usize, usize, Vec<String>, PathBuf), String> {
    let manifest = client.fetch_manifest(job_id)?;
    let total_files = manifest.files.len();
    let total_bytes: u64 = manifest
        .files
        .iter()
        .fold(0u64, |acc, f| acc.saturating_add(f.size_bytes));

    let job_staging_dir =
        client.download_and_verify_job_with_progress(&config.staging_dir, &manifest, |prog| {
            observer.on_progress(Some(prog));
        })?;

    observer.on_progress(Some(TransferProgress {
        job_id: job_id.to_string(),
        phase: TransferPhase::Organizing,
        current_file: String::new(),
        file_index: total_files,
        total_files,
        bytes_done: total_bytes,
        bytes_total: total_bytes,
    }));

    let labels = config.release_labels();
    let summary = organize_directory(
        &job_staging_dir,
        &config.organized_dir,
        &config.untagged_dir,
        &labels,
    )?;

    if job_staging_dir.exists() {
        if let Err(err) = fs::remove_dir_all(&job_staging_dir) {
            warn!(
                job_id = %job_id,
                dir = %job_staging_dir.display(),
                error = %err,
                "failed to clean up job staging directory after organization"
            );
        }
    }

    // Record organized state before ACK so a transient ACK error never triggers re-download.
    db.record_job(
        job_id,
        JobStatus::Organized,
        summary.organized_count,
        summary.untagged_count,
    )?;

    observer.on_progress(Some(TransferProgress {
        job_id: job_id.to_string(),
        phase: TransferPhase::Acknowledging,
        current_file: String::new(),
        file_index: total_files,
        total_files,
        bytes_done: total_bytes,
        bytes_total: total_bytes,
    }));

    client.send_ack(job_id, summary.organized_count, summary.untagged_count)?;

    db.record_job(
        job_id,
        JobStatus::Acked,
        summary.organized_count,
        summary.untagged_count,
    )?;

    let destination_dir = summary
        .primary_destination
        .unwrap_or_else(|| config.organized_dir.clone());

    Ok((
        summary.organized_count,
        summary.untagged_count,
        summary.release_titles,
        destination_dir,
    ))
}

/// Processes a local handoff folder containing `_ready.json`, verifying SHA-256 and file sizes
/// before organizing into `organized_dir` / `untagged_dir`. Useful for local smoke tests.
pub fn run_local_dir_once(config: &Config, local_dir: &Path) -> Result<SyncCycleReport, String> {
    let db = StateDb::open(&config.state_db_path)?;
    let manifest = verify_local_manifest(local_dir)?;

    let mut report = SyncCycleReport::default();

    if let Some(existing) = db.get_job(&manifest.job_id)? {
        info!(
            job_id = %manifest.job_id,
            status = ?existing.status,
            "local job_id already recorded in state database; skipping"
        );
        return Ok(report);
    }

    let labels = config.release_labels();
    let summary = organize_directory(
        local_dir,
        &config.organized_dir,
        &config.untagged_dir,
        &labels,
    )?;

    db.record_job(
        &manifest.job_id,
        JobStatus::Acked,
        summary.organized_count,
        summary.untagged_count,
    )?;

    report.jobs_processed = 1;
    report.organized_count = summary.organized_count;
    report.untagged_count = summary.untagged_count;
    Ok(report)
}

/// Runs the resident daemon: starts the Tailscale-tolerant `/wake` + `/health` HTTP server,
/// runs an immediate startup sync, and sleeps on a Condvar (0% CPU) until woken by
/// `POST /wake` or `poll_interval_secs`.
pub fn run_daemon(config: &Config, signal: Arc<WakeSignal>) -> Result<(), String> {
    let _wake_server = start_wake_server_resilient(
        &config.wake_bind_addr,
        config.lan_token.clone(),
        Arc::clone(&signal),
        DEFAULT_WAKE_BIND_RETRY_INTERVAL,
        |_| {},
    )?;

    let poll_interval = Duration::from_secs(config.poll_interval_secs);
    info!(
        poll_interval_secs = config.poll_interval_secs,
        "daemon started; performing initial sync"
    );

    loop {
        if signal.is_shutdown() {
            break;
        }

        match sync_pending_once(config) {
            Ok(report) => {
                if report.jobs_processed > 0 || report.jobs_reacked > 0 || report.jobs_failed > 0 {
                    info!(
                        processed = report.jobs_processed,
                        reacked = report.jobs_reacked,
                        failed = report.jobs_failed,
                        organized = report.organized_count,
                        untagged = report.untagged_count,
                        "sync cycle completed"
                    );
                }
            }
            Err(err) => {
                error!(error = %err, "sync cycle encountered an error; will retry on wake or next poll");
            }
        }

        if !signal.wait_or_timeout(poll_interval) {
            break;
        }
    }

    info!("daemon shutting down cleanly");
    Ok(())
}
