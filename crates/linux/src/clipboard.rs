//! What crosses the bridge: what is sent on entering Windows, what is set on coming back.

use std::fmt;
use std::io::Cursor;

use image::{ImageFormat, ImageReader, Limits};
use passerelle_proto::{ClipboardContent, Fingerprint, MAX_CONTENT_LEN, normalize_text};

use crate::shell::ShellClipboard;

/// Most memory the decoder may use for a received image (an 8192 × 8192 RGBA image).
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;

/// Why the Linux clipboard is not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    Empty,
    Secret,
    NotUtf8,
    TooLarge(usize),
    /// Same as the last synchronized content: Windows has it, or something newer.
    Unchanged,
}

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Skip::Empty => f.write_str("empty"),
            Skip::Secret => f.write_str("secret"),
            Skip::NotUtf8 => f.write_str("text is not UTF-8"),
            Skip::TooLarge(len) => {
                write!(f, "too large, {len} bytes, maximum {MAX_CONTENT_LEN}")
            }
            Skip::Unchanged => f.write_str("unchanged since the last sync"),
        }
    }
}

/// The content to send to Windows, from what the extension read.
pub fn outgoing(
    read: ShellClipboard,
    last_synced: Option<&Fingerprint>,
) -> Result<ClipboardContent, Skip> {
    let content = match read {
        ShellClipboard::Empty => return Err(Skip::Empty),
        ShellClipboard::Secret => return Err(Skip::Secret),
        ShellClipboard::Text(bytes) => {
            let text = String::from_utf8(bytes).map_err(|_| Skip::NotUtf8)?;
            ClipboardContent::Text(normalize_text(&text))
        }
        ShellClipboard::Png(png) => ClipboardContent::Png(png),
    };
    if content.is_empty() {
        return Err(Skip::Empty);
    }
    if content.len() > MAX_CONTENT_LEN {
        return Err(Skip::TooLarge(content.len()));
    }
    if last_synced == Some(&content.fingerprint()) {
        return Err(Skip::Unchanged);
    }
    Ok(content)
}

/// Why a content received from Windows is not set.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    #[error("empty")]
    Empty,
    #[error("invalid image: {0}")]
    InvalidImage(#[from] image::ImageError),
}

/// The content to set in the Linux clipboard, from what Windows sent: text with LF line
/// endings, an image decoded and encoded again so that only pixels go through.
///
/// Decoding is CPU-bound: call it outside the async runtime's threads.
pub fn incoming(content: ClipboardContent) -> Result<ClipboardContent, Refused> {
    if content.is_empty() {
        return Err(Refused::Empty);
    }
    Ok(match content {
        ClipboardContent::Text(text) => ClipboardContent::Text(normalize_text(&text)),
        ClipboardContent::Png(png) => ClipboardContent::Png(reencode_png(&png)?),
    })
}

fn reencode_png(png: &[u8]) -> Result<Vec<u8>, image::ImageError> {
    let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let image = reader.decode()?;
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, ImageFormat::Png)?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn text_goes_with_lf() {
        let sent = outgoing(ShellClipboard::Text(b"a\r\nb\rc".to_vec()), None).unwrap();
        assert_eq!(sent, ClipboardContent::Text("a\nb\nc".into()));
    }

    #[test]
    fn image_goes_as_is() {
        let image = png(2, 2);
        let sent = outgoing(ShellClipboard::Png(image.clone()), None).unwrap();
        assert_eq!(sent, ClipboardContent::Png(image));
    }

    #[test]
    fn secret_empty_and_invalid_text_stay() {
        assert_eq!(outgoing(ShellClipboard::Secret, None), Err(Skip::Secret));
        assert_eq!(outgoing(ShellClipboard::Empty, None), Err(Skip::Empty));
        assert_eq!(
            outgoing(ShellClipboard::Text(Vec::new()), None),
            Err(Skip::Empty)
        );
        assert_eq!(
            outgoing(ShellClipboard::Text(vec![0xff, 0xfe]), None),
            Err(Skip::NotUtf8)
        );
    }

    #[test]
    fn size_limit_is_inclusive() {
        let at_limit = ShellClipboard::Text(vec![b'a'; MAX_CONTENT_LEN]);
        assert!(outgoing(at_limit, None).is_ok());
        let over = ShellClipboard::Png(vec![0; MAX_CONTENT_LEN + 1]);
        assert_eq!(
            outgoing(over, None),
            Err(Skip::TooLarge(MAX_CONTENT_LEN + 1))
        );
    }

    #[test]
    fn last_synced_content_is_not_sent_again() {
        let synced = ClipboardContent::Text("a\nb".into()).fingerprint();
        // Same text once normalized.
        assert_eq!(
            outgoing(ShellClipboard::Text(b"a\r\nb".to_vec()), Some(&synced)),
            Err(Skip::Unchanged)
        );
        assert!(outgoing(ShellClipboard::Text(b"a\nc".to_vec()), Some(&synced)).is_ok());
    }

    #[test]
    fn received_text_is_normalized() {
        let set = incoming(ClipboardContent::Text("a\r\nb".into())).unwrap();
        assert_eq!(set, ClipboardContent::Text("a\nb".into()));
    }

    #[test]
    fn received_image_is_reencoded() {
        let mut sent = png(3, 2);
        // Trailing bytes after IEND: a decoder ignores them, re-encoding drops them.
        sent.extend_from_slice(b"trailing");
        let ClipboardContent::Png(set) = incoming(ClipboardContent::Png(sent.clone())).unwrap()
        else {
            panic!("expected an image");
        };
        assert_ne!(set, sent);
        let decoded = image::load_from_memory_with_format(&set, ImageFormat::Png).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (3, 2));
    }

    #[test]
    fn received_garbage_image_is_refused() {
        let err = incoming(ClipboardContent::Png(b"not a png".to_vec())).unwrap_err();
        assert!(matches!(err, Refused::InvalidImage(_)));
    }

    #[test]
    fn image_too_large_to_decode_is_refused() {
        // A tiny PNG announcing a 100000 x 100000 image: the limits stop it before allocating.
        let mut bomb = png(1, 1);
        // IHDR: length at 8..12, type and data at 12..29, CRC at 29..33.
        bomb[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let crc = crc32(&bomb[12..29]);
        bomb[29..33].copy_from_slice(&crc.to_be_bytes());
        let err = incoming(ClipboardContent::Png(bomb)).unwrap_err();
        assert!(
            matches!(err, Refused::InvalidImage(image::ImageError::Limits(_))),
            "{err}"
        );
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
}
