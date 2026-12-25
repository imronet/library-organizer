use std::path::Path;

use lofty::config::ParseOptions;
use lofty::prelude::{Accessor, ItemKey, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{ItemValue, Tag};

pub const AUDIO_EXTENSIONS: &[&str] = &["m4a", "flac", "mp3", "wav"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioMetadata {
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub principal_artist: String,
    pub album: String,
    pub year: String,
    pub track_total: u32,
}

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            AUDIO_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
        .unwrap_or(false)
}

/// Extracts normalized audio metadata from `.m4a` (ALAC/AAC), `.flac`, `.mp3`, or `.wav`.
/// Returns `Ok(None)` if the file has neither artist/album_artist nor album tags.
pub fn extract_metadata(path: &Path) -> Result<Option<AudioMetadata>, String> {
    let tagged_file = Probe::open(path)
        .map_err(|e| format!("failed to open audio file '{}': {e}", path.display()))?
        .options(ParseOptions::new().read_properties(false))
        .read()
        .map_err(|e| format!("failed to read tags from '{}': {e}", path.display()))?;

    let mut ordered_tags: Vec<&Tag> = Vec::new();
    if let Some(primary) = tagged_file.primary_tag() {
        ordered_tags.push(primary);
    }
    for tag in tagged_file.tags() {
        if !ordered_tags
            .iter()
            .any(|existing| std::ptr::eq(*existing, tag))
        {
            ordered_tags.push(tag);
        }
    }

    if ordered_tags.is_empty() {
        return Ok(None);
    }

    let mut title = String::new();
    let mut artist = String::new();
    let mut album_artist = String::new();
    let mut album = String::new();
    let mut year = String::new();
    let mut track_total: u32 = 0;

    for tag in ordered_tags {
        if title.is_empty() {
            if let Some(v) = tag.title() {
                let s = v.trim();
                if !s.is_empty() {
                    title = s.to_string();
                }
            }
        }
        if artist.is_empty() {
            if let Some(v) = tag.artist() {
                let s = v.trim();
                if !s.is_empty() {
                    artist = s.to_string();
                }
            }
        }
        if album_artist.is_empty() {
            if let Some(v) = extract_album_artist(tag) {
                album_artist = v;
            }
        }
        if album.is_empty() {
            if let Some(v) = tag.album() {
                let s = v.trim();
                if !s.is_empty() {
                    album = s.to_string();
                }
            }
        }
        if year.is_empty() {
            if let Some(v) = extract_year(tag) {
                year = v;
            }
        }
        if track_total == 0 {
            if let Some(v) = extract_track_total(tag) {
                track_total = v;
            }
        }
    }

    let principal_artist = if !album_artist.is_empty() {
        album_artist.clone()
    } else {
        artist.clone()
    };

    if principal_artist.is_empty() && album.is_empty() {
        return Ok(None);
    }

    if title.is_empty() {
        title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Desconocido")
            .trim()
            .to_string();
    }

    let final_artist = if principal_artist.is_empty() {
        "Desconocido".to_string()
    } else {
        principal_artist
    };

    let final_album = if album.is_empty() {
        "Desconocido".to_string()
    } else {
        album
    };

    let final_year = if year.is_empty() {
        "Desconocido".to_string()
    } else {
        year
    };

    Ok(Some(AudioMetadata {
        title,
        artist,
        album_artist,
        principal_artist: final_artist,
        album: final_album,
        year: final_year,
        track_total,
    }))
}

fn extract_album_artist(tag: &Tag) -> Option<String> {
    if let Some(v) = tag.get_string(&ItemKey::AlbumArtist) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    for item in tag.items() {
        if let ItemKey::Unknown(key) = item.key() {
            let lower = key.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "albumartist" | "album_artist" | "album artist" | "aart" | "tpe2"
            ) {
                if let ItemValue::Text(v) | ItemValue::Locator(v) = item.value() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
    }
    None
}

fn extract_year(tag: &Tag) -> Option<String> {
    if let Some(y) = tag.year() {
        if (1000..=9999).contains(&y) {
            return Some(format!("{y:04}"));
        }
    }

    let date_keys = [
        ItemKey::RecordingDate,
        ItemKey::Year,
        ItemKey::OriginalReleaseDate,
        ItemKey::ReleaseDate,
    ];
    for key in &date_keys {
        if let Some(raw) = tag.get_string(key) {
            if let Some(y) = parse_four_digit_year(raw) {
                return Some(y);
            }
        }
    }

    for item in tag.items() {
        if let ItemKey::Unknown(key) = item.key() {
            let lower = key.to_ascii_lowercase();
            if matches!(lower.as_str(), "date" | "year" | "tdrc" | "tyer") {
                if let ItemValue::Text(raw) = item.value() {
                    if let Some(y) = parse_four_digit_year(raw) {
                        return Some(y);
                    }
                }
            }
        }
    }

    None
}

fn parse_four_digit_year(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 4 && trimmed.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
        return Some(trimmed[..4].to_string());
    }
    None
}

fn extract_track_total(tag: &Tag) -> Option<u32> {
    if let Some(total) = tag.track_total() {
        if total > 0 {
            return Some(total);
        }
    }

    if let Some(raw) = tag.get_string(&ItemKey::TrackTotal) {
        if let Some(total) = parse_positive_u32(raw) {
            return Some(total);
        }
    }

    if let Some(raw) = tag.get_string(&ItemKey::TrackNumber) {
        if let Some(total) = parse_slash_total(raw) {
            return Some(total);
        }
    }

    for item in tag.items() {
        if let ItemKey::Unknown(key) = item.key() {
            let lower = key.to_ascii_lowercase();
            if matches!(lower.as_str(), "tracktotal" | "totaltracks") {
                if let ItemValue::Text(raw) = item.value() {
                    if let Some(total) = parse_positive_u32(raw) {
                        return Some(total);
                    }
                }
            } else if matches!(lower.as_str(), "tracknumber" | "trck" | "trkn") {
                if let ItemValue::Text(raw) = item.value() {
                    if let Some(total) = parse_slash_total(raw) {
                        return Some(total);
                    }
                }
            }
        }
    }

    None
}

fn parse_positive_u32(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    trimmed.parse::<u32>().ok().filter(|&v| v > 0)
}

fn parse_slash_total(raw: &str) -> Option<u32> {
    let (_, rhs) = raw.split_once('/')?;
    parse_positive_u32(rhs)
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;

    use tempfile::tempdir;

    use super::*;

    /// Writes a synthetic valid FLAC file containing STREAMINFO + optional VORBIS_COMMENT block.
    fn write_synthetic_flac(path: &Path, comments: &[(&str, &str)]) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"fLaC");

        let has_comments = !comments.is_empty();
        let streaminfo_header = if has_comments { 0x00u8 } else { 0x80u8 };
        bytes.extend_from_slice(&[streaminfo_header, 0x00, 0x00, 0x22]);
        let mut streaminfo = [0u8; 34];
        streaminfo[0] = 0x10;
        streaminfo[2] = 0x10;
        streaminfo[10] = 0x0A;
        streaminfo[11] = 0xC4;
        streaminfo[12] = 0x42;
        streaminfo[13] = 0xF0;
        bytes.extend_from_slice(&streaminfo);

        if has_comments {
            let mut vc = Vec::new();
            let vendor = b"library-organizer-test";
            vc.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            vc.extend_from_slice(vendor);
            vc.extend_from_slice(&(comments.len() as u32).to_le_bytes());
            for (k, v) in comments {
                let entry = format!("{k}={v}");
                vc.extend_from_slice(&(entry.len() as u32).to_le_bytes());
                vc.extend_from_slice(entry.as_bytes());
            }
            let vc_len = vc.len() as u32;
            bytes.push(0x80 | 0x04); // last block + VORBIS_COMMENT (4)
            bytes.push(((vc_len >> 16) & 0xFF) as u8);
            bytes.push(((vc_len >> 8) & 0xFF) as u8);
            bytes.push((vc_len & 0xFF) as u8);
            bytes.extend_from_slice(&vc);
        }

        // Minimal frame sync bytes after metadata blocks.
        bytes.extend_from_slice(&[0xFF, 0xF8, 0x00, 0x00]);

        let mut f = File::create(path).unwrap();
        f.write_all(&bytes).unwrap();
    }

    fn mp4_atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn mp4_text_item(fourcc: &[u8; 4], text: &str) -> Vec<u8> {
        let mut data_payload = Vec::with_capacity(8 + text.len());
        data_payload.extend_from_slice(&1u32.to_be_bytes()); // UTF-8 type indicator
        data_payload.extend_from_slice(&0u32.to_be_bytes()); // locale
        data_payload.extend_from_slice(text.as_bytes());
        let data = mp4_atom(b"data", &data_payload);
        mp4_atom(fourcc, &data)
    }

    fn mp4_trkn_item(track: u16, total: u16) -> Vec<u8> {
        let mut data_payload = Vec::with_capacity(16);
        data_payload.extend_from_slice(&0u32.to_be_bytes()); // implicit binary
        data_payload.extend_from_slice(&0u32.to_be_bytes()); // locale
        data_payload.extend_from_slice(&0u16.to_be_bytes());
        data_payload.extend_from_slice(&track.to_be_bytes());
        data_payload.extend_from_slice(&total.to_be_bytes());
        data_payload.extend_from_slice(&0u16.to_be_bytes());
        let data = mp4_atom(b"data", &data_payload);
        mp4_atom(b"trkn", &data)
    }

    /// Writes a synthetic valid MP4/M4A file with ftyp + moov/udta/meta/ilst atoms.
    fn write_synthetic_mp4(path: &Path, ilst_items: &[Vec<u8>]) {
        let ftyp = mp4_atom(b"ftyp", b"M4A \x00\x00\x00\x00M4A mp42isom");

        let mut mvhd_payload = vec![0u8; 100];
        mvhd_payload[12..16].copy_from_slice(&44100u32.to_be_bytes());
        mvhd_payload[16..20].copy_from_slice(&44100u32.to_be_bytes());
        let mvhd = mp4_atom(b"mvhd", &mvhd_payload);

        let mut hdlr_payload = vec![0u8; 25];
        hdlr_payload[8..12].copy_from_slice(b"mdir");
        hdlr_payload[12..16].copy_from_slice(b"appl");
        let hdlr = mp4_atom(b"hdlr", &hdlr_payload);

        let mut ilst_payload = Vec::new();
        for item in ilst_items {
            ilst_payload.extend_from_slice(item);
        }
        let ilst = mp4_atom(b"ilst", &ilst_payload);

        let mut meta_payload = vec![0u8; 4];
        meta_payload.extend_from_slice(&hdlr);
        meta_payload.extend_from_slice(&ilst);
        let meta = mp4_atom(b"meta", &meta_payload);
        let udta = mp4_atom(b"udta", &meta);

        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&mvhd);
        moov_payload.extend_from_slice(&udta);
        let moov = mp4_atom(b"moov", &moov_payload);

        let mut f = File::create(path).unwrap();
        f.write_all(&ftyp).unwrap();
        f.write_all(&moov).unwrap();
    }

    #[test]
    fn extracts_flac_vorbis_metadata_and_track_total() {
        let dir = tempdir().unwrap();
        let flac_path = dir.path().join("01_track.flac");
        write_synthetic_flac(
            &flac_path,
            &[
                ("TITLE", "Solar Flare"),
                ("ARTIST", "Feat Guest"),
                ("ALBUMARTIST", "Main Artist"),
                ("ALBUM", "Night EP"),
                ("DATE", "2024-09-15"),
                ("TRACKNUMBER", "1"),
                ("TOTALTRACKS", "4"),
            ],
        );

        let meta = extract_metadata(&flac_path).unwrap().unwrap();
        assert_eq!(meta.title, "Solar Flare");
        assert_eq!(meta.principal_artist, "Main Artist");
        assert_eq!(meta.album, "Night EP");
        assert_eq!(meta.year, "2024");
        assert_eq!(meta.track_total, 4);
    }

    #[test]
    fn extracts_mp4_alac_metadata_and_trkn_total() {
        let dir = tempdir().unwrap();
        let m4a_path = dir.path().join("01_single.m4a");
        write_synthetic_mp4(
            &m4a_path,
            &[
                mp4_text_item(&[0xA9, b'n', b'a', b'm'], "One Shot"),
                mp4_text_item(&[0xA9, b'A', b'R', b'T'], "Solo Act"),
                mp4_text_item(b"aART", "Album Boss"),
                mp4_text_item(&[0xA9, b'a', b'l', b'b'], "One Shot"),
                mp4_text_item(&[0xA9, b'd', b'a', b'y'], "2025-02-14"),
                mp4_trkn_item(1, 1),
            ],
        );

        let meta = extract_metadata(&m4a_path).unwrap().unwrap();
        assert_eq!(meta.title, "One Shot");
        assert_eq!(meta.principal_artist, "Album Boss");
        assert_eq!(meta.album, "One Shot");
        assert_eq!(meta.year, "2025");
        assert_eq!(meta.track_total, 1);
    }

    #[test]
    fn returns_none_when_artist_and_album_missing() {
        let dir = tempdir().unwrap();
        let flac_path = dir.path().join("untagged.flac");
        write_synthetic_flac(&flac_path, &[("TITLE", "Only Title")]);

        assert!(extract_metadata(&flac_path).unwrap().is_none());
    }
}
