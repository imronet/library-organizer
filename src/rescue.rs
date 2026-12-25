use std::fs;
use std::path::{Path, PathBuf};

use tracing::{info, warn};

use crate::metadata::is_audio_file;
use crate::organizer::{
    limpiar_nombre_directorio, move_file_idempotent, remove_empty_dirs, MoveOutcome,
    MANIFEST_FILENAME,
};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RescueSummary {
    pub matched_count: usize,
    pub moved_count: usize,
    pub duplicates_removed: usize,
    pub unmatched_count: usize,
}

#[derive(Debug, Clone)]
struct AlbumTarget {
    path: PathBuf,
    album_lower: String,
    artist_lower: String,
}

/// Manual orphan file rescue (covers, PDFs, booklets) using fuzzy folder/filename matching
/// against `<dest>/<Year>/<Artist>/<Type>/<Album>`.
/// Never invoked automatically inside the daemon.
pub fn rescue_orphans(source: &Path, dest: &Path, dry_run: bool) -> Result<RescueSummary, String> {
    if !source.exists() {
        return Err(format!(
            "source directory '{}' does not exist",
            source.display()
        ));
    }
    if !dest.exists() {
        return Err(format!(
            "destination library '{}' does not exist",
            dest.display()
        ));
    }

    let targets = index_organized_albums(dest)?;
    info!(
        indexed_albums = targets.len(),
        dry_run, "mapped organized library for manual orphan rescue"
    );

    let mut summary = RescueSummary::default();
    walk_and_rescue(source, source, &targets, dry_run, &mut summary)?;

    if !dry_run {
        remove_empty_dirs(source);
    }

    info!(
        matched = summary.matched_count,
        moved = summary.moved_count,
        duplicates_removed = summary.duplicates_removed,
        unmatched = summary.unmatched_count,
        dry_run,
        "manual orphan rescue finished"
    );

    Ok(summary)
}

fn index_organized_albums(dest: &Path) -> Result<Vec<AlbumTarget>, String> {
    let mut targets = Vec::new();
    for year_dir in sorted_subdirs(dest)? {
        for artist_dir in sorted_subdirs(&year_dir)? {
            let artist_lower = artist_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            for type_dir in sorted_subdirs(&artist_dir)? {
                for album_dir in sorted_subdirs(&type_dir)? {
                    let album_lower = album_dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if album_lower.is_empty() {
                        continue;
                    }
                    targets.push(AlbumTarget {
                        path: album_dir,
                        album_lower,
                        artist_lower: artist_lower.clone(),
                    });
                }
            }
        }
    }
    Ok(targets)
}

fn sorted_subdirs(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", dir.display()))?;
    for entry_res in entries {
        let entry =
            entry_res.map_err(|e| format!("failed to read entry in '{}': {e}", dir.display()))?;
        let path = entry.path();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn walk_and_rescue(
    source_root: &Path,
    current_dir: &Path,
    targets: &[AlbumTarget],
    dry_run: bool,
    summary: &mut RescueSummary,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = fs::read_dir(current_dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", current_dir.display()))?
        .filter_map(|e| e.ok().map(|v| v.path()))
        .collect();
    entries.sort();

    let is_root = current_dir == source_root;
    let folder_name = current_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| limpiar_nombre_directorio(s).to_lowercase())
        .unwrap_or_default();
    let parent_name = if !is_root {
        current_dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|s| limpiar_nombre_directorio(s).to_lowercase())
            .unwrap_or_default()
    } else {
        String::new()
    };

    for path in entries {
        if path.is_dir() {
            walk_and_rescue(source_root, &path, targets, dry_run, summary)?;
            continue;
        }
        if !path.is_file() {
            continue;
        }

        let Some(file_name_os) = path.file_name() else {
            continue;
        };
        let file_name = file_name_os.to_string_lossy();
        if is_audio_file(&path)
            || file_name.starts_with('.')
            || file_name.eq_ignore_ascii_case(MANIFEST_FILENAME)
        {
            continue;
        }

        let file_stem_lower = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();

        let target_dir = find_best_target(
            targets,
            is_root,
            &folder_name,
            &parent_name,
            &file_stem_lower,
        );

        match target_dir {
            None => {
                summary.unmatched_count += 1;
            }
            Some(dest_album_dir) => {
                summary.matched_count += 1;
                if dry_run {
                    info!(
                        source = %path.display(),
                        destination = %dest_album_dir.join(file_name_os).display(),
                        "[dry-run] would rescue orphan file"
                    );
                } else {
                    match move_file_idempotent(&path, dest_album_dir, file_name_os) {
                        Ok(MoveOutcome::Moved(final_path))
                        | Ok(MoveOutcome::Versioned(final_path)) => {
                            summary.moved_count += 1;
                            info!(
                                source = %path.display(),
                                destination = %final_path.display(),
                                "rescued orphan file"
                            );
                        }
                        Ok(MoveOutcome::AlreadyPresent(existing_path)) => {
                            summary.duplicates_removed += 1;
                            info!(
                                source = %path.display(),
                                existing = %existing_path.display(),
                                "removed identical duplicate orphan"
                            );
                        }
                        Err(err) => {
                            warn!(
                                file = %path.display(),
                                error = %err,
                                "failed to rescue orphan file"
                            );
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

fn find_best_target<'a>(
    targets: &'a [AlbumTarget],
    is_root: bool,
    folder_name: &str,
    parent_name: &str,
    file_stem_lower: &str,
) -> Option<&'a Path> {
    let mut candidates: Vec<&AlbumTarget> = Vec::new();
    for target in targets {
        let folder_match = !is_root
            && !folder_name.is_empty()
            && (folder_name.contains(&target.album_lower)
                || target.album_lower.contains(folder_name));
        let file_match =
            target.album_lower.len() > 3 && file_stem_lower.contains(&target.album_lower);

        if folder_match || file_match {
            candidates.push(target);
        }
    }

    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0].path.as_path());
    }

    for candidate in &candidates {
        if !candidate.artist_lower.is_empty()
            && (parent_name.contains(&candidate.artist_lower)
                || file_stem_lower.contains(&candidate.artist_lower))
        {
            return Some(candidate.path.as_path());
        }
    }

    Some(candidates[0].path.as_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rescue_supports_dry_run_and_moves_orphans_on_live_run() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("source");
        let dest = dir.path().join("dest");

        let album_dir = dest
            .join("2023")
            .join("Boards of Canada")
            .join("Álbumes")
            .join("Geogaddi");
        fs::create_dir_all(&album_dir).unwrap();

        let orphan_folder = src.join("Boards of Canada").join("Geogaddi");
        fs::create_dir_all(&orphan_folder).unwrap();
        let cover_src = orphan_folder.join("cover.jpg");
        fs::write(&cover_src, b"jpeg-cover").unwrap();

        let dry = rescue_orphans(&src, &dest, true).unwrap();
        assert_eq!(dry.matched_count, 1);
        assert_eq!(dry.moved_count, 0);
        assert!(cover_src.exists());
        assert!(!album_dir.join("cover.jpg").exists());

        let live = rescue_orphans(&src, &dest, false).unwrap();
        assert_eq!(live.matched_count, 1);
        assert_eq!(live.moved_count, 1);
        assert!(!cover_src.exists());
        assert!(album_dir.join("cover.jpg").exists());
    }
}
