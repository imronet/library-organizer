use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Organized,
    Acked,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            JobStatus::Organized => "organized",
            JobStatus::Acked => "acked",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "organized" => Some(JobStatus::Organized),
            "acked" => Some(JobStatus::Acked),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub job_id: String,
    pub status: JobStatus,
    pub organized_count: usize,
    pub untagged_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredJobSummary {
    pub job_id: String,
    pub status: JobStatus,
    pub organized_count: usize,
    pub untagged_count: usize,
    pub updated_at: i64,
}

pub struct StateDb {
    conn: Connection,
}

impl StateDb {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed to create state db directory '{}': {e}",
                        parent.display()
                    )
                })?;
            }
        }

        let conn = Connection::open(path)
            .map_err(|e| format!("failed to open SQLite db '{}': {e}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("failed to set SQLite busy_timeout: {e}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS jobs (
                 job_id TEXT PRIMARY KEY,
                 status TEXT NOT NULL,
                 organized_count INTEGER NOT NULL DEFAULT 0,
                 untagged_count INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );",
        )
        .map_err(|e| format!("failed to initialize SQLite schema: {e}"))?;

        Ok(Self { conn })
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<JobRecord>, String> {
        let row = self
            .conn
            .query_row(
                "SELECT job_id, status, organized_count, untagged_count FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| {
                    let id: String = r.get(0)?;
                    let status_str: String = r.get(1)?;
                    let organized: i64 = r.get(2)?;
                    let untagged: i64 = r.get(3)?;
                    Ok((id, status_str, organized, untagged))
                },
            )
            .optional()
            .map_err(|e| format!("failed to query job '{job_id}': {e}"))?;

        match row {
            None => Ok(None),
            Some((id, status_str, organized, untagged)) => {
                let status = JobStatus::parse(&status_str).ok_or_else(|| {
                    format!("unexpected job status '{status_str}' in state db for '{id}'")
                })?;
                Ok(Some(JobRecord {
                    job_id: id,
                    status,
                    organized_count: usize::try_from(organized).unwrap_or(0),
                    untagged_count: usize::try_from(untagged).unwrap_or(0),
                }))
            }
        }
    }

    pub fn record_job(
        &self,
        job_id: &str,
        status: JobStatus,
        organized_count: usize,
        untagged_count: usize,
    ) -> Result<(), String> {
        let now = unix_timestamp_secs();
        let org_i64 = i64::try_from(organized_count).unwrap_or(i64::MAX);
        let unt_i64 = i64::try_from(untagged_count).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "INSERT INTO jobs (job_id, status, organized_count, untagged_count, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(job_id) DO UPDATE SET
                     status = excluded.status,
                     organized_count = excluded.organized_count,
                     untagged_count = excluded.untagged_count,
                     updated_at = excluded.updated_at",
                params![job_id, status.as_str(), org_i64, unt_i64, now],
            )
            .map_err(|e| format!("failed to persist job '{job_id}': {e}"))?;
        Ok(())
    }

    pub fn list_recent_jobs(&self, limit: usize) -> Result<Vec<StoredJobSummary>, String> {
        let lim = i64::try_from(limit).unwrap_or(50);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT job_id, status, organized_count, untagged_count, updated_at
                 FROM jobs
                 ORDER BY updated_at DESC, rowid DESC
                 LIMIT ?1",
            )
            .map_err(|e| format!("failed to prepare recent jobs query: {e}"))?;

        let rows = stmt
            .query_map(params![lim], |r| {
                let id: String = r.get(0)?;
                let status_str: String = r.get(1)?;
                let organized: i64 = r.get(2)?;
                let untagged: i64 = r.get(3)?;
                let updated_at: i64 = r.get(4)?;
                Ok((id, status_str, organized, untagged, updated_at))
            })
            .map_err(|e| format!("failed to execute recent jobs query: {e}"))?;

        let mut results = Vec::new();
        for row in rows {
            let (id, status_str, organized, untagged, updated_at) =
                row.map_err(|e| format!("failed to decode job row: {e}"))?;
            if let Some(status) = JobStatus::parse(&status_str) {
                results.push(StoredJobSummary {
                    job_id: id,
                    status,
                    organized_count: usize::try_from(organized).unwrap_or(0),
                    untagged_count: usize::try_from(untagged).unwrap_or(0),
                    updated_at,
                });
            }
        }
        Ok(results)
    }
}

fn unix_timestamp_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn persists_and_updates_job_state() {
        let dir = tempdir().unwrap();
        let db = StateDb::open(&dir.path().join("state.db")).unwrap();

        assert_eq!(db.get_job("job-1").unwrap(), None);

        db.record_job("job-1", JobStatus::Organized, 10, 1).unwrap();
        let rec = db.get_job("job-1").unwrap().unwrap();
        assert_eq!(rec.status, JobStatus::Organized);
        assert_eq!(rec.organized_count, 10);
        assert_eq!(rec.untagged_count, 1);

        db.record_job("job-1", JobStatus::Acked, 10, 1).unwrap();
        let rec = db.get_job("job-1").unwrap().unwrap();
        assert_eq!(rec.status, JobStatus::Acked);
    }
}
