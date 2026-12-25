use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::metadata::{extract_metadata, is_audio_file};
use crate::security::{hex_encode, is_windows_reserved_name, sha256_file};

pub const DEFAULT_SINGLES_DIR: &str = "Singles";
pub const DEFAULT_EPS_DIR: &str = "EPs";
pub const DEFAULT_ALBUMS_DIR: &str = "Álbumes";
pub const MANIFEST_FILENAME: &str = "_ready.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseTypeLabels {
    pub singles: String,
    pub eps: String,
    pub albums: String,
}

impl Default for ReleaseTypeLabels {
    fn default() -> Self {
        Self {
            singles: DEFAULT_SINGLES_DIR.to_string(),
            eps: DEFAULT_EPS_DIR.to_string(),
            albums: DEFAULT_ALBUMS_DIR.to_string(),
        }
    }
}

fn ep_regex() -> &'static Regex {
    static EP_RE: OnceLock<Regex> = OnceLock::new();
    EP_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s\-\(\[])ep(?:$|[\s\.\)\]])")
            .expect("EP boundary regex must compile")
    })
}

/// Classifies a release into Singles, EPs, or Albums (default "Álbumes").
/// Uses strict token boundaries for EP so words like "Episode", "Epoch", or "Step." never false-positive.
pub fn determinar_tipo_lanzamiento<'a>(
    album: &str,
    track_total: u32,
    labels: &'a ReleaseTypeLabels,
) -> &'a str {
    let album_lower = album.to_lowercase();
    if track_total == 1 || album_lower.contains("- single") {
        return &labels.singles;
    }
    if ep_regex().is_match(album) {
        return &labels.eps;
    }
    &labels.albums
}

/// Sanitizes a directory name for Windows filesystems:
/// - replaces `<>:"/\|?*` and ASCII control characters with `_`
/// - trims leading spaces and trailing dots/spaces
/// - prefixes reserved Windows device names (CON, PRN, AUX, NUL, COM1-9, LPT1-9)
/// - falls back to "Desconocido" if empty
pub fn limpiar_nombre_directorio(nombre: &str) -> String {
    let mut sanitized = String::with_capacity(nombre.len());
    for ch in nombre.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (ch as u32) < 0x20
        {
            sanitized.push('_');
        } else {
            sanitized.push(ch);
        }
    }

    let trimmed = sanitized
        .trim_start_matches(' ')
        .trim_end_matches(['.', ' ']);

    if trimmed.is_empty() {
        return "Desconocido".to_string();
    }

    if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveOutcome {
    Moved(PathBuf),
    AlreadyPresent(PathBuf),
    Versioned(PathBuf),
}

/// Moves `src` into `dest_dir/file_name` idempotently using SHA-256 comparison:
/// - If destination does not exist: atomic rename (or copy+verify+remove across volumes).
/// - If destination exists with identical SHA-256: removes `src` without creating duplicates.
/// - If destination exists with different SHA-256: finds first deterministic `_v2`, `_v3`, ...
///   (also deduplicating against existing versioned files) and logs a warning.
pub fn move_file_idempotent(
    src: &Path,
    dest_dir: &Path,
    file_name: &OsStr,
) -> Result<MoveOutcome, String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create directory '{}': {e}", dest_dir.display()))?;

    let initial_dest = dest_dir.join(file_name);
    if !initial_dest.exists() {
        move_file_atomic_or_copy(src, &initial_dest, None)?;
        return Ok(MoveOutcome::Moved(initial_dest));
    }

    let src_hash =
        sha256_file(src).map_err(|e| format!("failed to hash source '{}': {e}", src.display()))?;
    let existing_hash = sha256_file(&initial_dest).map_err(|e| {
        format!(
            "failed to hash existing destination '{}': {e}",
            initial_dest.display()
        )
    })?;

    if src_hash == existing_hash {
        fs::remove_file(src)
            .map_err(|e| format!("failed to remove duplicate source '{}': {e}", src.display()))?;
        debug!(
            source = %src.display(),
            destination = %initial_dest.display(),
            "identical file already present at destination; removed staged copy"
        );
        return Ok(MoveOutcome::AlreadyPresent(initial_dest));
    }

    let file_path = Path::new(file_name);
    let stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = file_path.extension().and_then(|s| s.to_str());

    let mut version: u32 = 2;
    loop {
        let candidate_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem}_v{version}.{e}"),
            _ => format!("{stem}_v{version}"),
        };
        let candidate = dest_dir.join(&candidate_name);
        if !candidate.exists() {
            warn!(
                source = %src.display(),
                existing = %initial_dest.display(),
                versioned = %candidate.display(),
                "destination file exists with different SHA-256; storing with deterministic version suffix"
            );
            move_file_atomic_or_copy(src, &candidate, Some(&src_hash))?;
            return Ok(MoveOutcome::Versioned(candidate));
        }

        let cand_hash = sha256_file(&candidate).map_err(|e| {
            format!(
                "failed to hash versioned destination '{}': {e}",
                candidate.display()
            )
        })?;
        if cand_hash == src_hash {
            fs::remove_file(src).map_err(|e| {
                format!("failed to remove duplicate source '{}': {e}", src.display())
            })?;
            debug!(
                source = %src.display(),
                destination = %candidate.display(),
                "identical file already present at versioned destination; removed staged copy"
            );
            return Ok(MoveOutcome::AlreadyPresent(candidate));
        }

        version = version
            .checked_add(1)
            .ok_or_else(|| "exhausted version suffixes while resolving collision".to_string())?;
    }
}

fn is_cross_device_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    // Windows ERROR_NOT_SAME_DEVICE = 17, POSIX EXDEV = 18
    matches!(err.raw_os_error(), Some(17) | Some(18))
}

/// Moves `src` to `dest` via `fs::rename`, falling back to streaming copy + SHA-256 verification
/// + atomic temp rename + remove if source and destination reside on different volumes.
pub fn move_file_atomic_or_copy(
    src: &Path,
    dest: &Path,
    known_src_hash: Option<&str>,
) -> Result<(), String> {
    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device_error(&err) => {
            let expected_hash = match known_src_hash {
                Some(h) => h.to_string(),
                None => sha256_file(src)
                    .map_err(|e| format!("failed to hash source '{}': {e}", src.display()))?,
            };
            copy_verify_and_replace(src, dest, &expected_hash)
        }
        Err(err) => Err(format!(
            "failed to move '{}' to '{}': {err}",
            src.display(),
            dest.display()
        )),
    }
}

fn copy_verify_and_replace(src: &Path, dest: &Path, expected_hash: &str) -> Result<(), String> {
    let dest_dir = dest
        .parent()
        .ok_or_else(|| format!("destination '{}' has no parent directory", dest.display()))?;
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("transfer");
    let pid = std::process::id();
    let temp_path = dest_dir.join(format!(".{file_name}.{pid}.tmp"));

    let copy_result = (|| -> Result<String, String> {
        let mut reader = File::open(src)
            .map_err(|e| format!("failed to open source '{}' for copy: {e}", src.display()))?;
        let mut writer = File::create(&temp_path).map_err(|e| {
            format!(
                "failed to create temp file '{}' for cross-volume copy: {e}",
                temp_path.display()
            )
        })?;

        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("failed to read '{}': {e}", src.display()))?;
            if n == 0 {
                break;
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| format!("failed to write '{}': {e}", temp_path.display()))?;
            hasher.update(&buf[..n]);
        }
        writer
            .sync_all()
            .map_err(|e| format!("failed to sync '{}': {e}", temp_path.display()))?;
        Ok(hex_encode(&hasher.finalize()))
    })();

    let copied_hash = match copy_result {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(&temp_path);
            return Err(e);
        }
    };

    if copied_hash != expected_hash {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "cross-volume copy SHA-256 mismatch for '{}' (expected {}, got {})",
            src.display(),
            expected_hash,
            copied_hash
        ));
    }

    if let Err(e) = fs::rename(&temp_path, dest) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to finalize cross-volume copy '{}' -> '{}': {e}",
            temp_path.display(),
            dest.display()
        ));
    }

    fs::remove_file(src).map_err(|e| {
        format!(
            "copied '{}' to '{}' but failed to remove source: {e}",
            src.display(),
            dest.display()
        )
    })?;
    Ok(())
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OrganizeSummary {
    pub organized_count: usize,
    pub untagged_count: usize,
    pub duplicates_skipped: usize,
    pub extras_moved: usize,
    pub primary_destination: Option<PathBuf>,
    pub release_titles: Vec<String>,
}

#[derive(Default)]
struct FolderBucket {
    audio_files: Vec<PathBuf>,
    extra_files: Vec<PathBuf>,
}

/// Organizes all audio and companion extra files under `source_root` into:
/// `<organized_dir>/<Year>/<Artist>/<Type>/<Album>/<filename>` or `<untagged_dir>/<filename>`.
///
/// Processes one complete subfolder at a time: moves all audio tracks first, computes the
/// majority destination album folder, and only then moves extra files (covers, PDFs, etc.)
/// to that majority folder.
pub fn organize_directory(
    source_root: &Path,
    organized_dir: &Path,
    untagged_dir: &Path,
    labels: &ReleaseTypeLabels,
) -> Result<OrganizeSummary, String> {
    if !source_root.exists() {
        return Err(format!(
            "source directory '{}' does not exist",
            source_root.display()
        ));
    }

    fs::create_dir_all(organized_dir).map_err(|e| {
        format!(
            "failed to create organized_dir '{}': {e}",
            organized_dir.display()
        )
    })?;
    fs::create_dir_all(untagged_dir).map_err(|e| {
        format!(
            "failed to create untagged_dir '{}': {e}",
            untagged_dir.display()
        )
    })?;

    let mut buckets: BTreeMap<PathBuf, FolderBucket> = BTreeMap::new();
    collect_files_by_folder(source_root, &mut buckets)?;

    let mut summary = OrganizeSummary::default();
    let mut global_votes: BTreeMap<PathBuf, usize> = BTreeMap::new();

    for (folder_path, mut bucket) in buckets {
        bucket.audio_files.sort();
        bucket.extra_files.sort();

        if bucket.audio_files.is_empty() {
            continue;
        }

        let mut destination_votes: BTreeMap<PathBuf, usize> = BTreeMap::new();

        for audio_path in &bucket.audio_files {
            let file_name = match audio_path.file_name() {
                Some(name) => name,
                None => continue,
            };

            let metadata = match extract_metadata(audio_path) {
                Ok(m) => m,
                Err(err) => {
                    warn!(
                        file = %audio_path.display(),
                        error = %err,
                        "failed to parse audio metadata; routing track to untagged"
                    );
                    None
                }
            };

            match metadata {
                None => {
                    let outcome = move_file_idempotent(audio_path, untagged_dir, file_name)?;
                    summary.untagged_count += 1;
                    if matches!(outcome, MoveOutcome::AlreadyPresent(_)) {
                        summary.duplicates_skipped += 1;
                    }
                }
                Some(meta) => {
                    let release_type =
                        determinar_tipo_lanzamiento(&meta.album, meta.track_total, labels);
                    let dir_year = limpiar_nombre_directorio(&meta.year);
                    let dir_artist = limpiar_nombre_directorio(&meta.principal_artist);
                    let dir_album = limpiar_nombre_directorio(&meta.album);

                    let album_dest = organized_dir
                        .join(dir_year)
                        .join(dir_artist)
                        .join(release_type)
                        .join(dir_album);

                    let release_label = format!("{} - {}", meta.principal_artist, meta.album);
                    if !summary.release_titles.contains(&release_label) {
                        summary.release_titles.push(release_label);
                    }

                    let outcome = move_file_idempotent(audio_path, &album_dest, file_name)?;
                    summary.organized_count += 1;
                    if matches!(outcome, MoveOutcome::AlreadyPresent(_)) {
                        summary.duplicates_skipped += 1;
                    }
                    *destination_votes.entry(album_dest.clone()).or_insert(0) += 1;
                    *global_votes.entry(album_dest).or_insert(0) += 1;
                }
            }
        }

        // Only after all audio tracks in this subfolder are processed, move extra files
        // (covers, PDFs, booklets) to the majority organized album directory.
        let extras_target = majority_destination(&destination_votes)
            .cloned()
            .unwrap_or_else(|| untagged_dir.to_path_buf());

        for extra_path in &bucket.extra_files {
            let file_name = match extra_path.file_name() {
                Some(name) => name,
                None => continue,
            };
            let outcome = move_file_idempotent(extra_path, &extras_target, file_name)?;
            match outcome {
                MoveOutcome::AlreadyPresent(_) => summary.duplicates_skipped += 1,
                MoveOutcome::Moved(_) | MoveOutcome::Versioned(_) => summary.extras_moved += 1,
            }
        }

        debug!(
            folder = %folder_path.display(),
            extras_target = %extras_target.display(),
            audio_tracks = bucket.audio_files.len(),
            extras = bucket.extra_files.len(),
            "finished organizing folder"
        );
    }

    summary.primary_destination = majority_destination(&global_votes).cloned();

    let manifest_path = source_root.join(MANIFEST_FILENAME);
    if manifest_path.is_file() {
        let _ = fs::remove_file(&manifest_path);
    }
    remove_empty_dirs(source_root);

    info!(
        organized = summary.organized_count,
        untagged = summary.untagged_count,
        duplicates_skipped = summary.duplicates_skipped,
        extras_moved = summary.extras_moved,
        "directory organization complete"
    );

    Ok(summary)
}

fn majority_destination(votes: &BTreeMap<PathBuf, usize>) -> Option<&PathBuf> {
    let mut best: Option<(&PathBuf, usize)> = None;
    for (dir, &count) in votes {
        match best {
            None => best = Some((dir, count)),
            Some((_, best_count)) if count > best_count => best = Some((dir, count)),
            _ => {}
        }
    }
    best.map(|(dir, _)| dir)
}

fn collect_files_by_folder(
    dir: &Path,
    buckets: &mut BTreeMap<PathBuf, FolderBucket>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", dir.display()))?;

    for entry_res in entries {
        let entry =
            entry_res.map_err(|e| format!("failed to read entry in '{}': {e}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| format!("failed to inspect '{}': {e}", path.display()))?;

        if file_type.is_symlink() {
            warn!(path = %path.display(), "skipping symlink inside staging directory");
            continue;
        }
        if file_type.is_dir() {
            collect_files_by_folder(&path, buckets)?;
        } else if file_type.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.eq_ignore_ascii_case(MANIFEST_FILENAME) {
                    continue;
                }
            }
            let parent = path.parent().unwrap_or(dir).to_path_buf();
            let bucket = buckets.entry(parent).or_default();
            if is_audio_file(&path) {
                bucket.audio_files.push(path);
            } else {
                bucket.extra_files.push(path);
            }
        }
    }
    Ok(())
}

pub fn remove_empty_dirs(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_empty_dirs(&path);
            let _ = fs::remove_dir(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;

    use tempfile::tempdir;

    use super::*;

    fn write_tagged_flac(
        path: &Path,
        artist: &str,
        album: &str,
        date: &str,
        total_tracks: u32,
        extra_pad: u8,
    ) {
        let mut comments: Vec<(String, String)> = Vec::new();
        if !artist.is_empty() || !album.is_empty() {
            comments.push(("TITLE".to_string(), "Track".to_string()));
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
        streaminfo[33] = extra_pad;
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

        bytes.extend_from_slice(&[0xFF, 0xF8, 0x00, extra_pad]);

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(&bytes).unwrap();
    }

    #[test]
    fn classifies_singles_eps_and_albums_without_false_positives() {
        let labels = ReleaseTypeLabels::default();

        // Singles
        assert_eq!(
            determinar_tipo_lanzamiento("Midnight", 1, &labels),
            "Singles"
        );
        assert_eq!(
            determinar_tipo_lanzamiento("Neon Lights - Single", 2, &labels),
            "Singles"
        );
        assert_eq!(
            determinar_tipo_lanzamiento("Track - SINGLE", 0, &labels),
            "Singles"
        );

        // Real EPs
        assert_eq!(determinar_tipo_lanzamiento("Kora EP", 4, &labels), "EPs");
        assert_eq!(determinar_tipo_lanzamiento("Mix - EP", 5, &labels), "EPs");
        assert_eq!(determinar_tipo_lanzamiento("EP.", 3, &labels), "EPs");
        assert_eq!(
            determinar_tipo_lanzamiento("Horizons (EP)", 4, &labels),
            "EPs"
        );
        assert_eq!(
            determinar_tipo_lanzamiento("Horizons [EP]", 4, &labels),
            "EPs"
        );
        assert_eq!(determinar_tipo_lanzamiento("EP", 3, &labels), "EPs");

        // Mandatory false-positive guards
        assert_eq!(
            determinar_tipo_lanzamiento("The Episode", 10, &labels),
            "Álbumes"
        );
        assert_eq!(
            determinar_tipo_lanzamiento("Sweet Epoch", 8, &labels),
            "Álbumes"
        );
        assert_eq!(
            determinar_tipo_lanzamiento("Next Step.", 12, &labels),
            "Álbumes"
        );
        assert_eq!(
            determinar_tipo_lanzamiento("Deep Cuts", 9, &labels),
            "Álbumes"
        );
    }

    #[test]
    fn sanitizes_windows_directory_names_and_reserved_devices() {
        assert_eq!(limpiar_nombre_directorio("AC/DC: Live?*"), "AC_DC_ Live__");
        assert_eq!(
            limpiar_nombre_directorio("Trailing Dots...  "),
            "Trailing Dots"
        );
        assert_eq!(limpiar_nombre_directorio("   ...  "), "Desconocido");
        assert_eq!(limpiar_nombre_directorio(""), "Desconocido");
        assert_eq!(limpiar_nombre_directorio("CON"), "_CON");
        assert_eq!(limpiar_nombre_directorio("nul"), "_nul");
        assert_eq!(limpiar_nombre_directorio("COM1"), "_COM1");
        assert_eq!(limpiar_nombre_directorio("LPT9.extra"), "_LPT9.extra");
        assert_eq!(limpiar_nombre_directorio("AUX."), "_AUX");
    }

    #[test]
    fn idempotent_move_deduplicates_exact_sha256_and_versions_mismatch() {
        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).unwrap();

        let f1 = src_dir.join("track.flac");
        fs::write(&f1, b"same-content").unwrap();
        let out1 = move_file_idempotent(&f1, &dst_dir, OsStr::new("track.flac")).unwrap();
        assert_eq!(out1, MoveOutcome::Moved(dst_dir.join("track.flac")));
        assert!(!f1.exists());

        // Exact duplicate: must NOT create _dup or _v2
        let f2 = src_dir.join("track.flac");
        fs::write(&f2, b"same-content").unwrap();
        let out2 = move_file_idempotent(&f2, &dst_dir, OsStr::new("track.flac")).unwrap();
        assert_eq!(
            out2,
            MoveOutcome::AlreadyPresent(dst_dir.join("track.flac"))
        );
        assert!(!f2.exists());
        assert!(!dst_dir.join("track_dup.flac").exists());
        assert!(!dst_dir.join("track_v2.flac").exists());

        // Different content: creates deterministic _v2
        let f3 = src_dir.join("track.flac");
        fs::write(&f3, b"different-master").unwrap();
        let out3 = move_file_idempotent(&f3, &dst_dir, OsStr::new("track.flac")).unwrap();
        assert_eq!(out3, MoveOutcome::Versioned(dst_dir.join("track_v2.flac")));
        assert!(dst_dir.join("track_v2.flac").exists());

        // Re-delivering the _v2 content deduplicates against _v2 instead of creating _v3
        let f4 = src_dir.join("track.flac");
        fs::write(&f4, b"different-master").unwrap();
        let out4 = move_file_idempotent(&f4, &dst_dir, OsStr::new("track.flac")).unwrap();
        assert_eq!(
            out4,
            MoveOutcome::AlreadyPresent(dst_dir.join("track_v2.flac"))
        );
        assert!(!dst_dir.join("track_v3.flac").exists());
    }

    #[test]
    fn moves_extras_only_after_all_tracks_to_majority_album_folder() {
        let dir = tempdir().unwrap();
        let staging = dir.path().join("staging");
        let album_src = staging.join("ReleaseFolder");
        let organized = dir.path().join("Organizada");
        let untagged = dir.path().join("Sin tags");

        // First file alphabetically is untagged! Legacy script.py dragged cover.jpg to Sin tags.
        write_tagged_flac(&album_src.join("00_bad.flac"), "", "", "", 0, 1);
        write_tagged_flac(
            &album_src.join("01_good.flac"),
            "Nils Frahm",
            "All Melody",
            "2018",
            12,
            2,
        );
        write_tagged_flac(
            &album_src.join("02_good.flac"),
            "Nils Frahm",
            "All Melody",
            "2018",
            12,
            3,
        );
        fs::write(album_src.join("cover.jpg"), b"fake-jpeg-bytes").unwrap();
        fs::write(album_src.join("booklet.pdf"), b"fake-pdf-bytes").unwrap();

        let summary = organize_directory(
            &staging,
            &organized,
            &untagged,
            &ReleaseTypeLabels::default(),
        )
        .unwrap();

        assert_eq!(summary.organized_count, 2);
        assert_eq!(summary.untagged_count, 1);
        assert_eq!(summary.extras_moved, 2);

        let expected_album_dir = organized
            .join("2018")
            .join("Nils Frahm")
            .join("Álbumes")
            .join("All Melody");
        assert!(expected_album_dir.join("01_good.flac").exists());
        assert!(expected_album_dir.join("02_good.flac").exists());
        assert!(expected_album_dir.join("cover.jpg").exists());
        assert!(expected_album_dir.join("booklet.pdf").exists());

        assert!(untagged.join("00_bad.flac").exists());
        assert!(!untagged.join("cover.jpg").exists());
        assert!(!untagged.join("booklet.pdf").exists());
    }
}
