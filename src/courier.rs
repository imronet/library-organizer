use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info};
use ureq::Agent;

static INIT_TLS_PROVIDER: Once = Once::new();

fn ensure_rustls_ring_provider() {
    INIT_TLS_PROVIDER.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

use crate::security::{
    encode_rel_path_for_url, hex_encode, percent_encode_segment, resolve_staging_path, sha256_file,
    validate_job_id, validate_rel_path,
};

pub const EXPECTED_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum PendingJobEntry {
    Id(String),
    Object { job_id: String },
}

impl PendingJobEntry {
    pub fn into_job_id(self) -> String {
        match self {
            Self::Id(id) => id,
            Self::Object { job_id } => job_id,
        }
    }

    pub fn job_id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Object { job_id } => job_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PendingResponse {
    pub jobs: Vec<PendingJobEntry>,
}

impl PendingResponse {
    pub fn into_job_ids(self) -> Vec<String> {
        self.jobs
            .into_iter()
            .map(PendingJobEntry::into_job_id)
            .collect()
    }
}

/// Builds `GET /handoff/jobs/<job_id>/files/<rel_path>` with segment-by-segment percent-encoding
/// (preserving `/` separators while encoding spaces, `&`, `#`, `?`, `%`, and UTF-8 bytes).
pub fn build_handoff_file_url(
    base_url: &str,
    job_id: &str,
    rel_path: &str,
) -> Result<String, String> {
    validate_job_id(job_id)?;
    let encoded_job_id = percent_encode_segment(job_id);
    let encoded_rel = encode_rel_path_for_url(rel_path)?;
    let trimmed_base = base_url.trim_end_matches('/');
    Ok(format!(
        "{trimmed_base}/handoff/jobs/{encoded_job_id}/files/{encoded_rel}"
    ))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestFile {
    pub rel_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JobManifest {
    pub schema_version: u32,
    pub job_id: String,
    pub created_at: String,
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AckPayload {
    pub job_id: String,
    pub organized_count: usize,
    pub untagged_count: usize,
    pub status: String,
}

impl JobManifest {
    pub fn validate(&self, expected_job_id: Option<&str>) -> Result<(), String> {
        if self.schema_version != EXPECTED_SCHEMA_VERSION {
            return Err(format!(
                "unsupported manifest schema_version {} (expected {EXPECTED_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        validate_job_id(&self.job_id)?;
        if let Some(expected) = expected_job_id {
            if self.job_id != expected {
                return Err(format!(
                    "manifest job_id '{}' does not match requested job_id '{}'",
                    self.job_id, expected
                ));
            }
        }
        for entry in &self.files {
            validate_rel_path(&entry.rel_path)?;
            if entry.sha256.len() != 64 || !entry.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "manifest entry '{}' has invalid sha256 '{}'",
                    entry.rel_path, entry.sha256
                ));
            }
        }
        Ok(())
    }
}

/// Validates every file listed in a local `_ready.json` manifest against size and SHA-256 on disk.
pub fn verify_local_manifest(local_dir: &Path) -> Result<JobManifest, String> {
    let manifest_path = local_dir.join(crate::organizer::MANIFEST_FILENAME);
    let raw = fs::read_to_string(&manifest_path).map_err(|e| {
        format!(
            "failed to read local manifest '{}': {e}",
            manifest_path.display()
        )
    })?;
    let manifest: JobManifest = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "failed to parse local manifest '{}': {e}",
            manifest_path.display()
        )
    })?;
    manifest.validate(None)?;

    let canonical_root = local_dir.canonicalize().map_err(|e| {
        format!(
            "failed to canonicalize local dir '{}': {e}",
            local_dir.display()
        )
    })?;

    for entry in &manifest.files {
        let rel = validate_rel_path(&entry.rel_path)?;
        let full_path = local_dir.join(&rel);
        let canonical_file = full_path.canonicalize().map_err(|e| {
            format!(
                "manifest file '{}' missing or unreadable at '{}': {e}",
                entry.rel_path,
                full_path.display()
            )
        })?;
        if !canonical_file.starts_with(&canonical_root) {
            return Err(format!(
                "manifest file '{}' escapes local dir '{}'",
                entry.rel_path,
                canonical_root.display()
            ));
        }

        let metadata = fs::metadata(&canonical_file).map_err(|e| {
            format!(
                "failed to stat local file '{}': {e}",
                canonical_file.display()
            )
        })?;
        if metadata.len() != entry.size_bytes {
            return Err(format!(
                "size mismatch for '{}': expected {} bytes, got {} bytes",
                entry.rel_path,
                entry.size_bytes,
                metadata.len()
            ));
        }

        let actual_sha = sha256_file(&canonical_file).map_err(|e| {
            format!(
                "failed to compute sha256 for '{}': {e}",
                canonical_file.display()
            )
        })?;
        if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
            return Err(format!(
                "SHA-256 mismatch for '{}': expected {}, got {}",
                entry.rel_path, entry.sha256, actual_sha
            ));
        }
    }

    Ok(manifest)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferPhase {
    DownloadingAndVerifying,
    Organizing,
    Acknowledging,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    pub job_id: String,
    pub phase: TransferPhase,
    pub current_file: String,
    pub file_index: usize,
    pub total_files: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

pub struct CourierClient {
    base_url: String,
    auth_header: String,
    agent: Agent,
}

impl CourierClient {
    pub fn new(base_url: &str, lan_token: &str, timeout_secs: u64) -> Self {
        ensure_rustls_ring_provider();
        let timeout = Duration::from_secs(timeout_secs);
        let config = ureq::config::Config::builder()
            .timeout_connect(Some(timeout))
            .timeout_send_request(Some(timeout))
            .timeout_recv_response(Some(timeout))
            .timeout_recv_body(Some(timeout))
            .build();
        let agent = Agent::new_with_config(config);

        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_header: format!("Bearer {lan_token}"),
            agent,
        }
    }

    pub fn fetch_pending(&self) -> Result<Vec<String>, String> {
        let url = format!("{}/handoff/pending", self.base_url);
        let mut resp = self
            .agent
            .get(&url)
            .header("Authorization", &self.auth_header)
            .call()
            .map_err(|e| format!("GET {url} failed: {e}"))?;

        let parsed: PendingResponse = resp
            .body_mut()
            .read_json()
            .map_err(|e| format!("failed to parse JSON from {url}: {e}"))?;
        Ok(parsed.into_job_ids())
    }

    pub fn build_file_url(&self, job_id: &str, rel_path: &str) -> Result<String, String> {
        build_handoff_file_url(&self.base_url, job_id, rel_path)
    }

    pub fn fetch_manifest(&self, job_id: &str) -> Result<JobManifest, String> {
        validate_job_id(job_id)?;
        let encoded_id = percent_encode_segment(job_id);
        let url = format!("{}/handoff/jobs/{encoded_id}/manifest", self.base_url);
        let mut resp = self
            .agent
            .get(&url)
            .header("Authorization", &self.auth_header)
            .call()
            .map_err(|e| format!("GET {url} failed: {e}"))?;

        let manifest: JobManifest = resp
            .body_mut()
            .read_json()
            .map_err(|e| format!("failed to parse manifest JSON from {url}: {e}"))?;
        manifest.validate(Some(job_id))?;
        Ok(manifest)
    }

    /// Downloads every file in `manifest` into `staging_dir/<job_id>`, verifying exact byte size
    /// and streaming SHA-256 against the manifest. Aborts immediately on any mismatch.
    pub fn download_and_verify_job(
        &self,
        staging_dir: &Path,
        manifest: &JobManifest,
    ) -> Result<PathBuf, String> {
        self.download_and_verify_job_with_progress(staging_dir, manifest, |_| {})
    }

    /// Same as `download_and_verify_job`, invoking `on_progress` as files and bytes are streamed
    /// and verified with SHA-256.
    pub fn download_and_verify_job_with_progress<F>(
        &self,
        staging_dir: &Path,
        manifest: &JobManifest,
        mut on_progress: F,
    ) -> Result<PathBuf, String>
    where
        F: FnMut(TransferProgress),
    {
        manifest.validate(None)?;

        let job_root = staging_dir.join(&manifest.job_id);
        fs::create_dir_all(&job_root).map_err(|e| {
            format!(
                "failed to create job staging directory '{}': {e}",
                job_root.display()
            )
        })?;

        // Pre-validate every rel_path and destination containment before issuing any file request.
        let mut planned_targets = Vec::with_capacity(manifest.files.len());
        let mut bytes_total: u64 = 0;
        for entry in &manifest.files {
            let target = resolve_staging_path(staging_dir, &manifest.job_id, &entry.rel_path)?;
            bytes_total = bytes_total.saturating_add(entry.size_bytes);
            planned_targets.push((entry, target));
        }

        let total_files = planned_targets.len();
        let mut completed_bytes: u64 = 0;

        for (idx, (entry, target)) in planned_targets.into_iter().enumerate() {
            let file_index = idx + 1;
            on_progress(TransferProgress {
                job_id: manifest.job_id.clone(),
                phase: TransferPhase::DownloadingAndVerifying,
                current_file: entry.rel_path.clone(),
                file_index,
                total_files,
                bytes_done: completed_bytes,
                bytes_total,
            });

            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed to create staging parent '{}': {e}",
                        parent.display()
                    )
                })?;
                // Re-verify canonical containment after creating parent directories.
                let _ = resolve_staging_path(staging_dir, &manifest.job_id, &entry.rel_path)?;
            }

            // Skip re-download if an existing staged file already matches exact size and SHA-256.
            if target.is_file() {
                if let Ok(meta) = fs::metadata(&target) {
                    if meta.len() == entry.size_bytes {
                        if let Ok(existing_hash) = sha256_file(&target) {
                            if existing_hash.eq_ignore_ascii_case(&entry.sha256) {
                                debug!(
                                    job_id = %manifest.job_id,
                                    rel_path = %entry.rel_path,
                                    "reusing already verified staged file"
                                );
                                completed_bytes = completed_bytes.saturating_add(entry.size_bytes);
                                on_progress(TransferProgress {
                                    job_id: manifest.job_id.clone(),
                                    phase: TransferPhase::DownloadingAndVerifying,
                                    current_file: entry.rel_path.clone(),
                                    file_index,
                                    total_files,
                                    bytes_done: completed_bytes,
                                    bytes_total,
                                });
                                continue;
                            }
                        }
                    }
                }
            }

            let url = self.build_file_url(&manifest.job_id, &entry.rel_path)?;
            let job_id_ref = &manifest.job_id;
            self.stream_file_verified(&url, &target, entry, |file_bytes| {
                on_progress(TransferProgress {
                    job_id: job_id_ref.clone(),
                    phase: TransferPhase::DownloadingAndVerifying,
                    current_file: entry.rel_path.clone(),
                    file_index,
                    total_files,
                    bytes_done: completed_bytes.saturating_add(file_bytes),
                    bytes_total,
                });
            })?;
            completed_bytes = completed_bytes.saturating_add(entry.size_bytes);
            on_progress(TransferProgress {
                job_id: manifest.job_id.clone(),
                phase: TransferPhase::DownloadingAndVerifying,
                current_file: entry.rel_path.clone(),
                file_index,
                total_files,
                bytes_done: completed_bytes,
                bytes_total,
            });
        }

        info!(
            job_id = %manifest.job_id,
            files = manifest.files.len(),
            "downloaded and verified all files for job"
        );
        Ok(job_root)
    }

    fn stream_file_verified<F>(
        &self,
        url: &str,
        target: &Path,
        entry: &ManifestFile,
        mut on_bytes: F,
    ) -> Result<(), String>
    where
        F: FnMut(u64),
    {
        let mut resp = self
            .agent
            .get(url)
            .header("Authorization", &self.auth_header)
            .call()
            .map_err(|e| format!("GET {url} failed: {e}"))?;

        let part_path = target.with_extension(match target.extension().and_then(|e| e.to_str()) {
            Some(ext) => format!("{ext}.part"),
            None => "part".to_string(),
        });

        let stream_res = (|| -> Result<(u64, String), String> {
            let mut reader = resp.body_mut().as_reader();
            let mut file = File::create(&part_path).map_err(|e| {
                format!(
                    "failed to create staged file '{}': {e}",
                    part_path.display()
                )
            })?;

            let mut hasher = Sha256::new();
            let mut total_bytes: u64 = 0;
            let mut last_reported_bytes: u64 = 0;
            let mut buf = [0u8; 64 * 1024];

            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| format!("stream read failed for {url}: {e}"))?;
                if n == 0 {
                    break;
                }
                total_bytes = total_bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| "downloaded byte counter overflow".to_string())?;
                if total_bytes > entry.size_bytes {
                    return Err(format!(
                        "download exceeded manifest size_bytes ({}) for '{}'",
                        entry.size_bytes, entry.rel_path
                    ));
                }
                file.write_all(&buf[..n]).map_err(|e| {
                    format!("failed to write staged file '{}': {e}", part_path.display())
                })?;
                hasher.update(&buf[..n]);

                if total_bytes.saturating_sub(last_reported_bytes) >= 256 * 1024 {
                    last_reported_bytes = total_bytes;
                    on_bytes(total_bytes);
                }
            }

            file.sync_all().map_err(|e| {
                format!("failed to sync staged file '{}': {e}", part_path.display())
            })?;
            Ok((total_bytes, hex_encode(&hasher.finalize())))
        })();

        let (bytes_written, computed_sha) = match stream_res {
            Ok(v) => v,
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                return Err(err);
            }
        };

        if bytes_written != entry.size_bytes {
            let _ = fs::remove_file(&part_path);
            return Err(format!(
                "size mismatch for '{}': expected {} bytes, got {} bytes",
                entry.rel_path, entry.size_bytes, bytes_written
            ));
        }

        if !computed_sha.eq_ignore_ascii_case(&entry.sha256) {
            let _ = fs::remove_file(&part_path);
            return Err(format!(
                "SHA-256 mismatch for '{}': expected {}, got {}",
                entry.rel_path, entry.sha256, computed_sha
            ));
        }

        if target.exists() {
            let _ = fs::remove_file(target);
        }
        fs::rename(&part_path, target).map_err(|e| {
            let _ = fs::remove_file(&part_path);
            format!(
                "failed to finalize staged file '{}' -> '{}': {e}",
                part_path.display(),
                target.display()
            )
        })?;

        Ok(())
    }

    pub fn send_ack(
        &self,
        job_id: &str,
        organized_count: usize,
        untagged_count: usize,
    ) -> Result<(), String> {
        validate_job_id(job_id)?;
        let encoded_id = percent_encode_segment(job_id);
        let url = format!("{}/handoff/jobs/{encoded_id}/ack", self.base_url);
        let payload = AckPayload {
            job_id: job_id.to_string(),
            organized_count,
            untagged_count,
            status: "delivered".to_string(),
        };

        self.agent
            .post(&url)
            .header("Authorization", &self.auth_header)
            .send_json(&payload)
            .map_err(|e| format!("POST {url} failed: {e}"))?;

        info!(
            job_id = %job_id,
            organized_count,
            untagged_count,
            "acknowledged job delivery to The Courier"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pending_response_real_courier_object_format() {
        let raw = r#"{
            "jobs": [
                {
                    "job_id": "a1b2c3d4-e5f6-4789-abcd-0123456789ef",
                    "status": "pending",
                    "created_at": "2026-12-25T14:30:00Z",
                    "finished_at": "2026-12-25T14:35:00Z"
                },
                {
                    "job_id": "11111111-2222-4333-8444-555555555555",
                    "status": "pending",
                    "created_at": "2026-12-25T14:36:00Z",
                    "finished_at": null,
                    "extra_field": "ignored"
                }
            ]
        }"#;

        let parsed: PendingResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(
            parsed.into_job_ids(),
            vec![
                "a1b2c3d4-e5f6-4789-abcd-0123456789ef".to_string(),
                "11111111-2222-4333-8444-555555555555".to_string(),
            ]
        );
    }

    #[test]
    fn parses_pending_response_legacy_string_format() {
        let raw = r#"{
            "jobs": [
                "job-2024-001",
                "a1b2c3d4-e5f6-4789-abcd-0123456789ef"
            ]
        }"#;

        let parsed: PendingResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(
            parsed.into_job_ids(),
            vec![
                "job-2024-001".to_string(),
                "a1b2c3d4-e5f6-4789-abcd-0123456789ef".to_string(),
            ]
        );
    }

    #[test]
    fn parses_pending_response_mixed_empty_and_rejects_missing_job_id() {
        let empty: PendingResponse = serde_json::from_str(r#"{"jobs":[]}"#).unwrap();
        assert!(empty.into_job_ids().is_empty());

        let mixed: PendingResponse = serde_json::from_str(
            r#"{
                "jobs": [
                    "legacy-job-01",
                    {
                        "job_id": "22222222-3333-4444-8555-666666666666",
                        "status": "pending"
                    }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            mixed.into_job_ids(),
            vec![
                "legacy-job-01".to_string(),
                "22222222-3333-4444-8555-666666666666".to_string(),
            ]
        );

        let invalid = serde_json::from_str::<PendingResponse>(r#"{"jobs":[{"status":"pending"}]}"#);
        assert!(invalid.is_err());
    }

    #[test]
    fn builds_file_url_encoding_spaces_ampersand_reserved_and_unicode_segments() {
        let job_id = "a1b2c3d4-e5f6-4789-abcd-0123456789ef";
        let rel_path = "music-test/alac/BARELY ALIVE & Kill the Noise/Answer The Phone - Single/01. Answer The Phone.m4a";

        let url = build_handoff_file_url("http://100.64.0.10:8765/", job_id, rel_path).unwrap();
        assert_eq!(
            url,
            "http://100.64.0.10:8765/handoff/jobs/a1b2c3d4-e5f6-4789-abcd-0123456789ef/files/music-test/alac/BARELY%20ALIVE%20%26%20Kill%20the%20Noise/Answer%20The%20Phone%20-%20Single/01.%20Answer%20The%20Phone.m4a"
        );

        let client = CourierClient::new("http://100.64.0.10:8765", "test-token", 15);
        assert_eq!(client.build_file_url(job_id, rel_path).unwrap(), url);

        let special_rel = "music-test/Björk & Friends/What? #1 100%/01. Café & Tea.m4a";
        let special_url = client.build_file_url(job_id, special_rel).unwrap();
        assert_eq!(
            special_url,
            "http://100.64.0.10:8765/handoff/jobs/a1b2c3d4-e5f6-4789-abcd-0123456789ef/files/music-test/Bj%C3%B6rk%20%26%20Friends/What%3F%20%231%20100%25/01.%20Caf%C3%A9%20%26%20Tea.m4a"
        );

        assert!(client.build_file_url(job_id, "../escape.m4a").is_err());
        assert!(client.build_file_url("../bad", rel_path).is_err());
    }
}
