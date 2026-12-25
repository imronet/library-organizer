use std::fs::File;
use std::hint::black_box;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Constant-time comparison for Bearer tokens.
/// Hashes both inputs with SHA-256 first so neither length nor prefix timing leaks.
pub fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let provided_digest = Sha256::digest(provided.as_bytes());
    let expected_digest = Sha256::digest(expected.as_bytes());

    let mut diff: u8 = 0;
    for (a, b) in provided_digest.iter().zip(expected_digest.iter()) {
        diff |= black_box(*a) ^ black_box(*b);
    }
    black_box(diff) == 0
}

pub fn extract_bearer_token(header_value: &str) -> Option<&str> {
    let token = header_value.strip_prefix("Bearer ")?;
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

pub fn is_windows_reserved_name(name: &str) -> bool {
    let trimmed = name.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return false;
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

pub fn validate_job_id(job_id: &str) -> Result<(), String> {
    if job_id.is_empty() || job_id.len() > 128 {
        return Err("job_id must be between 1 and 128 characters".to_string());
    }
    if job_id == "." || job_id == ".." || job_id.contains("..") {
        return Err(format!("invalid job_id '{job_id}': traversal sequence"));
    }
    if !job_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(format!(
            "invalid job_id '{job_id}': only ASCII alphanumeric, '-', '_', and '.' are allowed"
        ));
    }
    if is_windows_reserved_name(job_id) {
        return Err(format!(
            "invalid job_id '{job_id}': reserved Windows device name"
        ));
    }
    Ok(())
}

/// Validates a manifest `rel_path` strictly as a safe relative path without traversal,
/// drive letters, absolute roots, NUL bytes, or Windows reserved names.
pub fn validate_rel_path(rel_path: &str) -> Result<PathBuf, String> {
    if rel_path.is_empty() {
        return Err("rel_path must not be empty".to_string());
    }
    if rel_path.contains('\0') {
        return Err("rel_path contains NUL byte".to_string());
    }
    if rel_path.starts_with('/') || rel_path.starts_with('\\') {
        return Err(format!("rel_path '{rel_path}' must not be absolute"));
    }
    if rel_path.ends_with('/') || rel_path.ends_with('\\') {
        return Err(format!(
            "rel_path '{rel_path}' must point to a file, not a directory"
        ));
    }
    if rel_path.contains(':') {
        return Err(format!(
            "rel_path '{rel_path}' must not contain drive letters or colons"
        ));
    }

    let mut clean = PathBuf::new();
    for segment in rel_path.split(['/', '\\']) {
        if segment.is_empty() {
            return Err(format!("rel_path '{rel_path}' contains an empty segment"));
        }
        if segment == "." || segment == ".." {
            return Err(format!(
                "rel_path '{rel_path}' contains forbidden traversal segment '{segment}'"
            ));
        }
        if segment.chars().any(|c| c < ' ') {
            return Err(format!(
                "rel_path '{rel_path}' contains ASCII control characters"
            ));
        }
        if is_windows_reserved_name(segment) {
            return Err(format!(
                "rel_path '{rel_path}' contains reserved Windows name '{segment}'"
            ));
        }
        clean.push(segment);
    }

    let mut component_count = 0usize;
    for component in clean.components() {
        match component {
            Component::Normal(_) => component_count += 1,
            _ => {
                return Err(format!(
                    "rel_path '{rel_path}' contains non-normal path component"
                ));
            }
        }
    }
    if component_count == 0 {
        return Err(format!("rel_path '{rel_path}' has no path components"));
    }
    Ok(clean)
}

/// Resolves `staging_root/<job_id>/<rel_path>` and ensures it stays strictly inside `staging_root/<job_id>`.
pub fn resolve_staging_path(
    staging_root: &Path,
    job_id: &str,
    rel_path: &str,
) -> Result<PathBuf, String> {
    validate_job_id(job_id)?;
    let clean_rel = validate_rel_path(rel_path)?;
    let job_root = staging_root.join(job_id);
    let target = job_root.join(&clean_rel);

    if !target.starts_with(&job_root) {
        return Err(format!(
            "resolved path '{}' escapes job staging root '{}'",
            target.display(),
            job_root.display()
        ));
    }

    // If job_root already exists, verify canonicalized existing ancestor does not escape via symlinks.
    if job_root.exists() {
        let canonical_root = job_root.canonicalize().map_err(|e| {
            format!(
                "failed to canonicalize job staging root '{}': {e}",
                job_root.display()
            )
        })?;
        let mut cursor = target.as_path();
        while !cursor.exists() {
            match cursor.parent() {
                Some(parent) => cursor = parent,
                None => break,
            }
        }
        if cursor.exists() {
            let canonical_ancestor = cursor.canonicalize().map_err(|e| {
                format!(
                    "failed to canonicalize ancestor '{}': {e}",
                    cursor.display()
                )
            })?;
            if !canonical_ancestor.starts_with(&canonical_root) {
                return Err(format!(
                    "canonicalized path '{}' escapes job staging root '{}'",
                    canonical_ancestor.display(),
                    canonical_root.display()
                ));
            }
        }
    }

    Ok(target)
}

/// Percent-encodes each path segment of a validated `rel_path` for HTTP URLs.
pub fn encode_rel_path_for_url(rel_path: &str) -> Result<String, String> {
    let clean = validate_rel_path(rel_path)?;
    let mut encoded_segments = Vec::new();
    for component in clean.components() {
        if let Component::Normal(seg) = component {
            let seg_str = seg
                .to_str()
                .ok_or_else(|| "rel_path segment is not valid UTF-8".to_string())?;
            encoded_segments.push(percent_encode_segment(seg_str));
        }
    }
    Ok(encoded_segments.join("/"))
}

pub fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_token_comparison_works() {
        assert!(constant_time_token_eq(
            "secret-token-123",
            "secret-token-123"
        ));
        assert!(!constant_time_token_eq(
            "secret-token-124",
            "secret-token-123"
        ));
        assert!(!constant_time_token_eq("short", "secret-token-123"));
        assert!(!constant_time_token_eq("", ""));
    }

    #[test]
    fn blocks_path_traversal_and_absolute_paths() {
        let blocked = [
            "../evil",
            "..\\evil",
            "album/../../evil.flac",
            "C:\\Windows\\System32\\cmd.exe",
            "c:/windows/win.ini",
            "D:relative.m4a",
            "/etc/passwd",
            "\\\\server\\share\\file.flac",
            "folder/./track.m4a",
            "folder/CON.m4a",
            "NUL",
            "",
            "folder/",
            "a//b.m4a",
            "foo\0bar.m4a",
        ];

        for bad in blocked {
            assert!(
                validate_rel_path(bad).is_err(),
                "expected rel_path '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn accepts_valid_relative_paths() {
        let ok = validate_rel_path("Artist/Album (2024)/01 Track Name.m4a").unwrap();
        assert_eq!(
            ok,
            PathBuf::from("Artist")
                .join("Album (2024)")
                .join("01 Track Name.m4a")
        );

        let staging = Path::new("staging_root");
        let resolved = resolve_staging_path(staging, "job-001", "Album/01.flac").unwrap();
        assert!(resolved.starts_with(staging.join("job-001")));
    }

    #[test]
    fn percent_encodes_segments_for_url() {
        let encoded = encode_rel_path_for_url("Björk/Álbum #1/01 Track 100%.flac").unwrap();
        assert_eq!(
            encoded,
            "Bj%C3%B6rk/%C3%81lbum%20%231/01%20Track%20100%25.flac"
        );
    }
}
