use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::provider::{Attachment, ContentPart};

const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;

pub fn load_attachments(paths: &[PathBuf]) -> Result<Vec<ContentPart>> {
    paths
        .iter()
        .map(|path| load_attachment(path).map(|attachment| ContentPart::Attachment { attachment }))
        .collect()
}

fn load_attachment(path: &Path) -> Result<Attachment> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening attachment {}", path.display()))?;
    let size = file.metadata()?.len();
    if size > MAX_ATTACHMENT_BYTES {
        bail!(
            "attachment exceeds 20 MiB limit: {} ({size} bytes)",
            path.display()
        );
    }
    let bytes = read_bounded(file, &path.display().to_string())?;
    let media_type = attachment_media_type(path, &bytes)?;
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    Ok(Attachment {
        filename,
        media_type: media_type.to_string(),
        data: bytes,
    })
}

// Metadata can be stale or missing a size, e.g. for a pipe.
fn read_bounded(reader: impl Read, source: &str) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader
        .take(MAX_ATTACHMENT_BYTES + 1)
        .read_to_end(&mut data)
        .with_context(|| format!("reading media from {source}"))?;
    if data.len() as u64 > MAX_ATTACHMENT_BYTES {
        bail!("attachment exceeds 20 MiB limit: {source}");
    }
    Ok(data)
}

pub fn read_media(reader: impl Read) -> Result<Attachment> {
    let data = read_bounded(reader, "stdin")?;
    let (extension, media_type) = detect_format(&data).context(
        "expected PNG, JPEG, WebP, GIF, WAV, or MP3 on stdin; convert other formats first",
    )?;
    let kind = if media_type.starts_with("audio/") {
        "audio"
    } else {
        "image"
    };
    Ok(Attachment {
        filename: format!("{kind}.{extension}"),
        media_type: media_type.to_string(),
        data,
    })
}

fn detect_format(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("png", "image/png"))
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(("jpg", "image/jpeg"))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("webp", "image/webp"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("gif", "image/gif"))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some(("wav", "audio/wav"))
    } else if is_mp3(bytes) {
        Some(("mp3", "audio/mpeg"))
    } else {
        None
    }
}

fn is_mp3(bytes: &[u8]) -> bool {
    // ID3 is metadata, not a codec. Skip its synchsafe size before checking Layer III.
    let frames = if bytes.starts_with(b"ID3") && bytes.len() >= 10 {
        let size = bytes[6..10]
            .iter()
            .fold(0usize, |n, &b| (n << 7) | usize::from(b & 0x7f));
        bytes.get(10 + size..).unwrap_or_default()
    } else {
        bytes
    };
    matches!(frames, [0xff, b, c, _, ..] if b & 0xe6 == 0xe2 && b & 0x18 != 0x08 && c & 0xf0 != 0xf0 && c & 0x0c != 0x0c)
}

fn attachment_media_type(path: &Path, bytes: &[u8]) -> Result<&'static str> {
    let (format, media_type) = detect_format(bytes)
        .with_context(|| format!("unsupported attachment type: {}", path.display()))?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();
    let extension_matches = match format {
        "jpg" => matches!(extension.as_str(), "jpg" | "jpeg"),
        other => extension == other,
    };
    if !extension_matches {
        bail!(
            "attachment extension does not match detected {format} content: {}",
            path.display()
        );
    }
    Ok(media_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_media_does_not_drain_input() {
        let (file, path) =
            crate::random::create_temp_file(&std::env::temp_dir(), "mu-oversized-", ".wav")
                .unwrap();
        file.set_len(MAX_ATTACHMENT_BYTES + 1).unwrap();
        let error = load_attachment(&path).unwrap_err();
        std::fs::remove_file(path).unwrap();
        assert!(error.to_string().contains("20 MiB limit"));

        let mut input = b"\x89PNG\r\n\x1a\n"
            .as_slice()
            .chain(std::io::repeat(0))
            .take(MAX_ATTACHMENT_BYTES + 2);
        assert!(read_media(&mut input).is_err());
        assert_eq!(input.limit(), 1);
    }

    #[test]
    fn detects_supported_media_types_and_mismatches() {
        assert_eq!(
            attachment_media_type(Path::new("image.png"), b"\x89PNG\r\n\x1a\nrest").unwrap(),
            "image/png"
        );
        assert_eq!(
            attachment_media_type(
                Path::new("sound.mp3"),
                b"ID3\x04\0\0\0\0\0\x02ab\xff\xfb\x90\0"
            )
            .unwrap(),
            "audio/mpeg"
        );
        assert!(read_media(&b"\xff\xf1\x50\x80"[..]).is_err()); // AAC ADTS
        assert!(attachment_media_type(Path::new("wrong.jpg"), b"\x89PNG\r\n\x1a\nrest").is_err());
    }
}
