use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tracing::{error, info, warn};

use crate::config::Config;
use crate::courier::{verify_local_manifest, CourierClient};
use crate::organizer::organize_directory;
use crate::security::validate_job_id;
use crate::state::{JobStatus, StateDb};
use crate::wake::{start_wake_server, WakeSignal};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncCycleReport {
    pub jobs_processed: usize,
    pub jobs_reacked: usize,
    pub jobs_failed: usize,
    pub organized_count: usize,
    pub untagged_count: usize,
}

/// Runs a single synchronization pass against The Courier:
/// fetches pending jobs, verifies idempotency via SQLite, downloads + SHA-256 validates,
/// organizes files atomically, cleans staging, and sends ACK only after full success.
pub fn sync_pending_once(config: &Config) -> Result<SyncCycleReport, String> {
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
        return Ok(report);
    }

    info!(count = pending_jobs.len(), "found pending handoff jobs");

    for job_id in pending_jobs {
        if let Err(err) = validate_job_id(&job_id) {
            error!(job_id = %job_id, error = %err, "skipping invalid job_id from pending list");
            report.jobs_failed += 1;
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
                        }
                        Err(err) => {
                            error!(job_id = %job_id, error = %err, "failed to re-send ACK");
                            report.jobs_failed += 1;
                        }
                    }
                    continue;
                }
            }
        }

        match process_remote_job(config, &client, &db, &job_id) {
            Ok((org, unt)) => {
                report.jobs_processed += 1;
                report.organized_count += org;
                report.untagged_count += unt;
            }
            Err(err) => {
                error!(
                    job_id = %job_id,
                    error = %err,
                    "job processing failed; ACK withheld for retry"
                );
                report.jobs_failed += 1;
            }
        }
    }

    Ok(report)
}

fn process_remote_job(
    config: &Config,
    client: &CourierClient,
    db: &StateDb,
    job_id: &str,
) -> Result<(usize, usize), String> {
    let manifest = client.fetch_manifest(job_id)?;
    let job_staging_dir = client.download_and_verify_job(&config.staging_dir, &manifest)?;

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

    client.send_ack(job_id, summary.organized_count, summary.untagged_count)?;

    db.record_job(
        job_id,
        JobStatus::Acked,
        summary.organized_count,
        summary.untagged_count,
    )?;

    Ok((summary.organized_count, summary.untagged_count))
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

/// Runs the resident daemon: starts the `/wake` + `/health` HTTP server, runs an immediate
/// startup sync, and sleeps on a Condvar (0% CPU) until woken by `POST /wake` or `poll_interval_secs`.
pub fn run_daemon(config: &Config, signal: Arc<WakeSignal>) -> Result<(), String> {
    let _wake_server = start_wake_server(
        &config.wake_bind_addr,
        config.lan_token.clone(),
        Arc::clone(&signal),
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
