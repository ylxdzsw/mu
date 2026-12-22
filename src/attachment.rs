use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::provider::{Attachment, ContentPart};

const LOAD_MEDIA_LIMIT: u64 = 2 * 1024 * 1024;

pub fn load_attachments(paths: &[PathBuf]) -> Result<Vec<ContentPart>> {
    paths
        .iter()
        .map(|path| load_attachment(path).map(|attachment| ContentPart::Attachment { attachment }))
        .collect()
}

fn load_attachment(path: &Path) -> Result<Attachment> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading attachment {}", path.display()))?;
    let media_type = attachment_media_type(path, &bytes)?;
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    Ok(Attachment {
        filename,
        media_type: media_type.to_string(),
        data: bytes.into(),
    })
}

pub fn read_media(reader: impl Read, force: bool) -> Result<Attachment> {
    let mut data = Vec::new();
    reader
        .take(if force {
            u64::MAX
        } else {
            LOAD_MEDIA_LIMIT + 1
        })
        .read_to_end(&mut data)
        .context("reading media from stdin")?;
    if !force && data.len() as u64 > LOAD_MEDIA_LIMIT {
        bail!(
            "input exceeds 2 MiB. Crop, resize, or compress the image, or trim the audio. \
             Use load_media --force only as a last resort."
        );
    }
    let (extension, media_type) = validate_media(&data)?;
    let kind = if media_type.starts_with("audio/") {
        "audio"
    } else {
        "image"
    };
    Ok(Attachment {
        filename: format!("{kind}.{extension}"),
        media_type: media_type.to_string(),
        data: data.into(),
    })
}

fn validate_media(bytes: &[u8]) -> Result<(&'static str, &'static str)> {
    // Catch truncated pipes without decoding pixels or animation frames.
    let (extension, mime, complete) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        (
            "png",
            "image/png",
            bytes.ends_with(b"\0\0\0\0IEND\xae\x42\x60\x82"),
        )
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        ("jpg", "image/jpeg", bytes.ends_with(b"\xff\xd9"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ("gif", "image/gif", bytes.ends_with(b"\0;"))
    } else if bytes.starts_with(b"RIFF") && bytes.len() >= 12 {
        match &bytes[8..12] {
            b"WAVE" => return Ok(("wav", "audio/wav")),
            b"WEBP" => (
                "webp",
                "image/webp",
                u32::try_from(bytes.len() - 8).is_ok_and(|size| bytes[4..8] == size.to_le_bytes()),
            ),
            _ => bail!("unsupported RIFF format; expected WebP or WAV"),
        }
    } else if is_mp3(bytes) {
        return Ok(("mp3", "audio/mpeg"));
    } else {
        bail!("expected PNG, JPEG, WebP, GIF, WAV, or MP3; convert other formats first")
    };
    if !complete {
        bail!("invalid or truncated {mime} ({} bytes)", bytes.len());
    }
    Ok((extension, mime))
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
    let (format, media_type) =
        validate_media(bytes).with_context(|| format!("invalid attachment: {}", path.display()))?;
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
    fn load_media_accepts_two_mib_and_stops_at_the_first_excess_byte() {
        let wav = b"RIFF....WAVE".as_slice();
        let input = wav.chain(std::io::repeat(0)).take(LOAD_MEDIA_LIMIT);
        assert!(read_media(input, false).is_ok());

        for header in [wav, b"\x89PNG\r\n\x1a\n"] {
            let mut input = header.chain(std::io::repeat(0)).take(LOAD_MEDIA_LIMIT + 2);
            let error = read_media(&mut input, false).unwrap_err();
            assert!(error.to_string().contains("--force"));
            assert_eq!(input.limit(), 1);
        }
    }

    #[test]
    fn user_and_forced_attachments_have_no_size_cap() {
        use std::io::{Seek, Write};

        let (mut file, path) =
            crate::random::create_temp_file(&std::env::temp_dir(), "mu-oversized-", ".wav")
                .unwrap();
        let size = 21 * 1024 * 1024;
        file.write_all(b"RIFF....WAVE").unwrap();
        file.set_len(size as u64).unwrap();
        file.rewind().unwrap();
        let user = load_attachment(&path);
        std::fs::remove_file(path).unwrap();
        assert_eq!(user.unwrap().data.len(), size);
        assert_eq!(read_media(file, true).unwrap().data.len(), size);
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\npayload\0\0\0\0IEND\xae\x42\x60\x82";

    #[test]
    fn image_framing_checks_apply_even_when_forced() {
        for (mime, bytes) in [
            ("image/png", PNG),
            ("image/jpeg", b"\xff\xd8\xffpayload\xff\xd9"),
            ("image/webp", b"RIFF\x0c\0\0\0WEBPVP8L\0\0\0\0"),
            ("image/gif", b"GIF89apayload\0;"),
        ] {
            let attachment = read_media(bytes, false).unwrap();
            assert_eq!(&*attachment.data, bytes);
            assert_eq!(attachment.media_type, mime);
            assert!(read_media(&bytes[..bytes.len() - 1], true).is_err());
        }
    }

    #[test]
    fn detects_supported_media_types_and_mismatches() {
        assert_eq!(
            attachment_media_type(Path::new("image.png"), PNG).unwrap(),
            "image/png"
        );
        assert!(attachment_media_type(Path::new("wrong.jpg"), PNG).is_err());
        assert_eq!(
            attachment_media_type(
                Path::new("sound.mp3"),
                b"ID3\x04\0\0\0\0\0\x02ab\xff\xfb\x90\0"
            )
            .unwrap(),
            "audio/mpeg"
        );
        assert!(read_media(&b"\xff\xf1\x50\x80"[..], false).is_err()); // AAC ADTS
    }
}
