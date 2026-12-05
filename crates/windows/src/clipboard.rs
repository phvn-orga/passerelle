//! The Windows clipboard: what is set when Linux sends content, what answers a
//! `ClipboardPull`.
//!
//! The session only sees the [`Clipboard`] trait. The decisions are pure functions over a
//! [`Snapshot`] of the clipboard, tested without Win32: secret markers ([`is_secret`]), the
//! answer to a pull ([`answer_pull`]), DIB and PNG conversions. [`WindowsClipboard`] is the
//! real implementation, on `clipboard_win::raw` (safe functions only: the crate denies
//! `unsafe_code`). Its Win32 calls block: it runs them on `tokio::task::spawn_blocking`.
//!
//! Formats (`docs/design.md`, "Clipboard" and "Secret markers"):
//! - set: text as `CF_UNICODETEXT` with CRLF (`passerelle_proto::to_crlf`); PNG as the
//!   registered `PNG` format and `CF_DIB`.
//! - read: text wins over image; image from `PNG`, else `CF_DIBV5`, else `CF_DIB`.
//! - secret markers, registered formats: `ExcludeClipboardContentFromMonitorProcessing`
//!   present; `CanIncludeInClipboardHistory` DWORD 0; `CanUploadToCloudClipboard` DWORD 0;
//!   `Clipboard Viewer Ignore` present. All four are read.

use std::fmt;
use std::future::Future;
use std::io::Cursor;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use clipboard_win::formats::{CF_DIB, CF_DIBV5, CF_UNICODETEXT};
use clipboard_win::options::NoClear;
use clipboard_win::{ErrorCode, raw};
use image::error::{DecodingError, EncodingError, ImageFormatHint};
use image::{DynamicImage, ImageFormat};
use passerelle_proto::{ClipboardContent, MAX_CONTENT_LEN, normalize_text, to_crlf};
use tracing::warn;

/// Registered format names (`docs/design.md`, "Secret markers").
const FORMAT_PNG: &str = "PNG";
const MARKER_EXCLUDE: &str = "ExcludeClipboardContentFromMonitorProcessing";
const MARKER_HISTORY: &str = "CanIncludeInClipboardHistory";
const MARKER_CLOUD: &str = "CanUploadToCloudClipboard";
const MARKER_VIEWER_IGNORE: &str = "Clipboard Viewer Ignore";

/// Retries while another program holds the clipboard open. clipboard-win sleeps 5 ms
/// between attempts: about one second in all.
const OPEN_ATTEMPTS: usize = 200;

const FILE_HEADER_LEN: usize = 14;
const BITMAPCOREHEADER_LEN: usize = 12;
const BITMAPINFOHEADER_LEN: usize = 40;
const BITMAPV4HEADER_LEN: usize = 108;
const BI_BITFIELDS: u32 = 3;

/// What the session needs from the clipboard.
pub trait Clipboard: Send + Sync + 'static {
    /// Sets content received from Linux, then records the clipboard sequence number read
    /// right after, for [`Clipboard::pull`].
    fn set(&self, content: ClipboardContent) -> impl Future<Output = Result<(), SetError>> + Send;

    /// What to answer to a `ClipboardPull`.
    fn pull(&self) -> impl Future<Output = Result<Pull, ReadError>> + Send;
}

/// The answer to a `ClipboardPull`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pull {
    /// Send `ClipboardData` with this content: text normalized to LF, or PNG.
    Send(ClipboardContent),
    /// Send `ClipboardUnchanged`, for this reason (logged by the session).
    Unchanged(NotSent),
}

/// Why a pull answers `ClipboardUnchanged`. Display gives the log wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotSent {
    /// The sequence number is the one recorded after the last content set.
    Unchanged,
    /// A secret marker is present.
    Secret,
    /// Larger than `passerelle_proto::MAX_CONTENT_LEN`; the size in bytes.
    TooLarge(usize),
    /// Neither text nor image, or an empty one.
    Empty,
}

impl fmt::Display for NotSent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NotSent::Unchanged => "unchanged",
            NotSent::Secret => "secret",
            NotSent::TooLarge(_) => "too large",
            NotSent::Empty => "empty",
        })
    }
}

/// Why received content was not set. Either way the connection is kept.
#[derive(Debug, thiserror::Error)]
pub enum SetError {
    /// The PNG from Linux does not decode.
    #[error("invalid image: {0}")]
    InvalidImage(#[from] image::ImageError),
    /// A Win32 clipboard call failed (clipboard held by another program, for instance).
    #[error("clipboard unavailable: {0}")]
    Unavailable(String),
}

/// Why the clipboard could not be read for a pull. The session answers
/// `ClipboardUnchanged` and logs it.
#[derive(Debug, thiserror::Error)]
#[error("clipboard unavailable: {0}")]
pub struct ReadError(pub String);

/// The secret marker formats as found on the clipboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Markers {
    /// `ExcludeClipboardContentFromMonitorProcessing` is present.
    pub exclude_from_monitor: bool,
    /// Data of `CanIncludeInClipboardHistory`, when present.
    pub can_include_in_history: Option<Vec<u8>>,
    /// Data of `CanUploadToCloudClipboard`, when present.
    pub can_upload_to_cloud: Option<Vec<u8>>,
    /// `Clipboard Viewer Ignore` is present.
    pub viewer_ignore: bool,
}

/// An image as offered by the clipboard.
#[derive(Clone, PartialEq, Eq)]
pub enum RawImage {
    /// The registered `PNG` format.
    Png(Vec<u8>),
    /// `CF_DIBV5` or `CF_DIB`: a BITMAPINFOHEADER-family header and the pixels, no file header.
    Dib(Vec<u8>),
}

// Content never goes to logs: Debug shows the kind and size only.
impl fmt::Debug for RawImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RawImage::Png(bytes) => write!(f, "Png({} bytes)", bytes.len()),
            RawImage::Dib(bytes) => write!(f, "Dib({} bytes)", bytes.len()),
        }
    }
}

/// The clipboard as read for a pull. Content stays out of `Debug` (see [`RawImage`]).
#[derive(Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// `GetClipboardSequenceNumber` when the snapshot was read.
    pub sequence: u32,
    pub markers: Markers,
    /// `CF_UNICODETEXT`, decoded, terminating NUL removed. CRLF as Windows stores it.
    pub text: Option<String>,
    pub image: Option<RawImage>,
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("sequence", &self.sequence)
            .field("markers", &self.markers)
            .field("text", &self.text.as_ref().map(String::len))
            .field("image", &self.image)
            .finish()
    }
}

/// One of the four markers makes the content secret. A DWORD marker whose data is shorter
/// than a DWORD (unreadable, for instance) counts as secret: when in doubt, nothing is sent.
pub fn is_secret(markers: &Markers) -> bool {
    fn denies(dword: &Option<Vec<u8>>) -> bool {
        dword
            .as_ref()
            .is_some_and(|data| data.get(..4).is_none_or(|value| value == [0; 4]))
    }
    markers.exclude_from_monitor
        || markers.viewer_ignore
        || denies(&markers.can_include_in_history)
        || denies(&markers.can_upload_to_cloud)
}

/// The answer to a pull, given the sequence number recorded after the last content set
/// (`None` before any). Order: unchanged sequence, secret, then text over image (text
/// through `passerelle_proto::normalize_text`, DIB through [`dib_to_png`]), empty, too large.
pub fn answer_pull(snapshot: Snapshot, last_set: Option<u32>) -> Pull {
    if last_set == Some(snapshot.sequence) {
        return Pull::Unchanged(NotSent::Unchanged);
    }
    if is_secret(&snapshot.markers) {
        return Pull::Unchanged(NotSent::Secret);
    }
    let content = match (
        snapshot.text.filter(|text| !text.is_empty()),
        snapshot.image,
    ) {
        (Some(text), _) => Some(ClipboardContent::Text(normalize_text(&text))),
        (None, Some(RawImage::Png(png))) => Some(ClipboardContent::Png(png)),
        (None, Some(RawImage::Dib(dib))) => match dib_to_png(&dib) {
            Ok(png) => Some(ClipboardContent::Png(png)),
            Err(err) => {
                warn!("clipboard image not converted: {err}");
                None
            }
        },
        (None, None) => None,
    };
    match content {
        Some(content) if content.len() > MAX_CONTENT_LEN => {
            Pull::Unchanged(NotSent::TooLarge(content.len()))
        }
        Some(content) if !content.is_empty() => Pull::Send(content),
        _ => Pull::Unchanged(NotSent::Empty),
    }
}

/// A `CF_DIB` or `CF_DIBV5` payload to PNG, by prefixing the 14-byte BITMAPFILEHEADER whose
/// `bfOffBits` [`pixel_offset`] computes.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, image::ImageError> {
    let offset = pixel_offset(dib)
        .filter(|&offset| offset <= dib.len())
        .ok_or_else(|| invalid_dib("truncated or unsupported header"))?;
    let file_len =
        u32::try_from(FILE_HEADER_LEN + dib.len()).map_err(|_| invalid_dib("too large"))?;
    // offset <= dib.len(), so it fits as well.
    let offset = (FILE_HEADER_LEN + offset) as u32;

    let mut bmp = Vec::with_capacity(FILE_HEADER_LEN + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_len.to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&offset.to_le_bytes());
    bmp.extend_from_slice(dib);

    let image = image::load_from_memory_with_format(&bmp, ImageFormat::Bmp)?;
    encode_png(&image)
}

/// Where the pixels start in a packed DIB: after the header, the color masks and the color
/// table.
///
/// The masks of a `BI_BITFIELDS` DIB follow a BITMAPINFOHEADER. BITMAPV4HEADER and
/// BITMAPV5HEADER hold them inside the header, yet Microsoft documents them as following
/// those headers too, and writers differ: a copy of them right after the header is
/// recognized by its value and skipped, anything else is taken for the pixels.
fn pixel_offset(dib: &[u8]) -> Option<usize> {
    let header = usize::try_from(u32_at(dib, 0)?).ok()?;
    if header == BITMAPCOREHEADER_LEN {
        let bit_count = u16_at(dib, 10)?;
        let colors = if bit_count <= 8 { 1 << bit_count } else { 0 };
        return Some(header + 3 * colors);
    }
    if header < BITMAPINFOHEADER_LEN {
        return None;
    }
    let bit_count = u16_at(dib, 14)?;
    let compression = u32_at(dib, 16)?;
    let colors_used = usize::try_from(u32_at(dib, 32)?).ok()?;

    let masks = match (compression, header) {
        (BI_BITFIELDS, BITMAPINFOHEADER_LEN) => 12,
        (BI_BITFIELDS, header)
            if header >= BITMAPV4HEADER_LEN && dib.get(header..header + 12) == dib.get(40..52) =>
        {
            12
        }
        _ => 0,
    };
    let colors = match colors_used {
        0 if bit_count <= 8 => 1 << bit_count,
        used => used,
    };
    header
        .checked_add(masks)?
        .checked_add(colors.checked_mul(4)?)
}

/// A PNG to a `CF_DIB` payload: BITMAPINFOHEADER, 32 bits per pixel, `BI_RGB`, bottom-up,
/// BGRA. The plain header is the one every reader of `CF_DIB` knows; the alpha byte is
/// kept, readers that do not use it ignore it.
pub fn png_to_dib(png: &[u8]) -> Result<Vec<u8>, image::ImageError> {
    let rgba = image::load_from_memory_with_format(png, ImageFormat::Png)?.to_rgba8();
    let (width, height) = rgba.dimensions();
    let too_large = || {
        image::ImageError::Encoding(EncodingError::new(
            ImageFormatHint::Exact(ImageFormat::Bmp),
            "image too large for a DIB",
        ))
    };
    let pixels_len = u32::try_from(rgba.as_raw().len()).map_err(|_| too_large())?;
    let width = i32::try_from(width).map_err(|_| too_large())?;
    let height = i32::try_from(height).map_err(|_| too_large())?;

    let mut dib = Vec::with_capacity(BITMAPINFOHEADER_LEN + rgba.as_raw().len());
    dib.extend_from_slice(&(BITMAPINFOHEADER_LEN as u32).to_le_bytes());
    dib.extend_from_slice(&width.to_le_bytes());
    // A positive height means bottom-up rows.
    dib.extend_from_slice(&height.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&pixels_len.to_le_bytes());
    dib.extend_from_slice(&[0; 16]); // resolution, colors used, colors important
    // 4 bytes per pixel: rows are already DWORD aligned.
    for row in rgba.rows().rev() {
        for pixel in row {
            let [r, g, b, a] = pixel.0;
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    Ok(dib)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png)?;
    Ok(png.into_inner())
}

fn invalid_dib(reason: &'static str) -> image::ImageError {
    image::ImageError::Decoding(DecodingError::new(
        ImageFormatHint::Exact(ImageFormat::Bmp),
        reason,
    ))
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The real clipboard of the user's session.
#[derive(Debug, Default)]
pub struct WindowsClipboard {
    /// Sequence number recorded right after the last content set. Shared with the blocking
    /// job, which records it itself: a session aborted while the job runs must not lose it.
    last_set: Arc<Mutex<Option<u32>>>,
}

impl WindowsClipboard {
    pub fn new() -> Self {
        WindowsClipboard::default()
    }
}

fn lock(last_set: &Mutex<Option<u32>>) -> MutexGuard<'_, Option<u32>> {
    last_set.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Clipboard for WindowsClipboard {
    async fn set(&self, content: ClipboardContent) -> Result<(), SetError> {
        let last_set = Arc::clone(&self.last_set);
        tokio::task::spawn_blocking(move || {
            let sequence = set_blocking(content)?;
            *lock(&last_set) = Some(sequence);
            Ok(())
        })
        .await
        .map_err(|err| SetError::Unavailable(format!("clipboard task failed: {err}")))?
    }

    async fn pull(&self) -> Result<Pull, ReadError> {
        let last_set = *lock(&self.last_set);
        tokio::task::spawn_blocking(move || {
            read_blocking(last_set).map(|snapshot| answer_pull(snapshot, last_set))
        })
        .await
        .map_err(|err| ReadError(format!("clipboard task failed: {err}")))?
    }
}

/// What [`set_blocking`] puts on the clipboard.
enum Prepared {
    /// For `CF_UNICODETEXT`, with CRLF line endings.
    Text(String),
    /// For the registered `PNG` format and `CF_DIB`.
    Image { png: Vec<u8>, dib: Vec<u8> },
}

/// Converts content from Linux to the clipboard formats, before the clipboard is touched:
/// an invalid PNG leaves it as it was.
fn prepare(content: ClipboardContent) -> Result<Prepared, SetError> {
    Ok(match content {
        ClipboardContent::Text(text) => Prepared::Text(to_crlf(&text)),
        ClipboardContent::Png(png) => Prepared::Image {
            dib: png_to_dib(&png)?,
            png,
        },
    })
}

/// Sets the content, then returns the sequence number read once the clipboard is closed.
fn set_blocking(content: ClipboardContent) -> Result<u32, SetError> {
    let unavailable = |what: &str, err: ErrorCode| SetError::Unavailable(format!("{what}: {err}"));

    let prepared = prepare(content)?;
    let png_format = register(FORMAT_PNG).map_err(SetError::Unavailable)?;
    {
        let _open = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS)
            .map_err(|err| unavailable("open", err))?;
        raw::empty().map_err(|err| unavailable("empty", err))?;
        match prepared {
            Prepared::Text(text) => {
                raw::set_string_with(&text, NoClear).map_err(|err| unavailable("set text", err))?;
            }
            Prepared::Image { png, dib } => {
                raw::set_without_clear(png_format, &png)
                    .map_err(|err| unavailable("set PNG", err))?;
                raw::set_without_clear(CF_DIB, &dib)
                    .map_err(|err| unavailable("set CF_DIB", err))?;
            }
        }
    }
    // A set always moves the sequence: 0 here means it cannot be read.
    match sequence() {
        0 => Err(SetError::Unavailable(
            "no clipboard sequence number after setting".to_owned(),
        )),
        sequence => Ok(sequence),
    }
}

/// Reads the clipboard for a pull. The content is left out when it will not be sent anyway:
/// sequence unchanged since the last content set, or a secret marker present.
fn read_blocking(last_set: Option<u32>) -> Result<Snapshot, ReadError> {
    let unavailable = |what: &str, err: ErrorCode| ReadError(format!("{what}: {err}"));
    let exclude = register(MARKER_EXCLUDE).map_err(ReadError)?;
    let history = register(MARKER_HISTORY).map_err(ReadError)?;
    let cloud = register(MARKER_CLOUD).map_err(ReadError)?;
    let viewer_ignore = register(MARKER_VIEWER_IGNORE).map_err(ReadError)?;
    let png = register(FORMAT_PNG).map_err(ReadError)?;

    let _open = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS)
        .map_err(|err| unavailable("open", err))?;
    let mut snapshot = Snapshot {
        sequence: sequence(),
        markers: Markers {
            exclude_from_monitor: raw::is_format_avail(exclude),
            can_include_in_history: read_marker(history),
            can_upload_to_cloud: read_marker(cloud),
            viewer_ignore: raw::is_format_avail(viewer_ignore),
        },
        text: None,
        image: None,
    };
    if last_set == Some(snapshot.sequence) || is_secret(&snapshot.markers) {
        return Ok(snapshot);
    }

    if raw::is_format_avail(CF_UNICODETEXT) {
        let mut utf8 = Vec::new();
        raw::get_string(&mut utf8).map_err(|err| unavailable("read text", err))?;
        let text = String::from_utf8(utf8)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
        if !text.is_empty() {
            snapshot.text = Some(text);
            return Ok(snapshot);
        }
    }

    let read = |format: u32, what: &str| {
        let mut bytes = Vec::new();
        raw::get_vec(format, &mut bytes).map_err(|err| unavailable(what, err))?;
        Ok::<_, ReadError>(bytes)
    };
    snapshot.image = if raw::is_format_avail(png) {
        Some(RawImage::Png(read(png, "read PNG")?))
    } else if raw::is_format_avail(CF_DIBV5) {
        Some(RawImage::Dib(read(CF_DIBV5, "read CF_DIBV5")?))
    } else if raw::is_format_avail(CF_DIB) {
        Some(RawImage::Dib(read(CF_DIB, "read CF_DIB")?))
    } else {
        None
    };
    Ok(snapshot)
}

/// The data of a DWORD marker when present; empty when present but unreadable, which
/// [`is_secret`] treats as secret.
fn read_marker(format: u32) -> Option<Vec<u8>> {
    if !raw::is_format_avail(format) {
        return None;
    }
    let mut data = Vec::new();
    match raw::get_vec(format, &mut data) {
        Ok(_) => Some(data),
        Err(_) => Some(Vec::new()),
    }
}

fn register(name: &str) -> Result<u32, String> {
    raw::register_format(name)
        .map(NonZeroU32::get)
        .ok_or_else(|| format!("cannot register clipboard format {name}"))
}

/// The clipboard sequence number. Windows returns 0 in a logon session where nothing was copied
/// yet, and also without `WINSTA_ACCESSCLIPBOARD` access. A pull reads it with the clipboard
/// open, so access is granted there and 0 is a real value.
fn sequence() -> u32 {
    raw::seq_num().map_or(0, NonZeroU32::get)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const GRAY: [u8; 4] = [128, 128, 128, 255];

    /// 3x2: red, green, blue on top; white, black, gray below.
    const TOP: [[u8; 4]; 3] = [RED, GREEN, BLUE];
    const BOTTOM: [[u8; 4]; 3] = [WHITE, BLACK, GRAY];

    fn snapshot(sequence: u32) -> Snapshot {
        Snapshot {
            sequence,
            markers: Markers::default(),
            text: Some("hello".to_owned()),
            image: None,
        }
    }

    fn secret_with(markers: Markers) -> Pull {
        answer_pull(
            Snapshot {
                markers,
                ..snapshot(2)
            },
            Some(1),
        )
    }

    fn pixels(png: &[u8]) -> RgbaImage {
        image::load_from_memory_with_format(png, ImageFormat::Png)
            .expect("valid PNG")
            .to_rgba8()
    }

    fn assert_pixels(png: &[u8], rows: &[&[[u8; 4]]]) {
        let image = pixels(png);
        assert_eq!(
            image.dimensions(),
            (rows[0].len() as u32, rows.len() as u32)
        );
        for (y, row) in rows.iter().enumerate() {
            for (x, expected) in row.iter().enumerate() {
                assert_eq!(
                    image.get_pixel(x as u32, y as u32),
                    &Rgba(*expected),
                    "pixel {x},{y}"
                );
            }
        }
    }

    /// A packed DIB: header of `header_len` bytes, then `after_header` (masks, color table),
    /// then the pixels. V4/V5 headers carry `masks` (R, G, B, A) in the header.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per header field under test"
    )]
    fn dib(
        header_len: u32,
        (width, height): (i32, i32),
        bit_count: u16,
        compression: u32,
        colors_used: u32,
        masks: [u32; 4],
        after_header: &[u8],
        pixels: &[u8],
    ) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&header_len.to_le_bytes());
        dib.extend_from_slice(&width.to_le_bytes());
        dib.extend_from_slice(&height.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&bit_count.to_le_bytes());
        dib.extend_from_slice(&compression.to_le_bytes());
        dib.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
        dib.extend_from_slice(&[0; 8]);
        dib.extend_from_slice(&colors_used.to_le_bytes());
        dib.extend_from_slice(&[0; 4]);
        if header_len as usize >= BITMAPV4HEADER_LEN {
            for mask in masks {
                dib.extend_from_slice(&mask.to_le_bytes());
            }
            dib.extend_from_slice(b"BGRs"); // LCS_sRGB
            dib.resize(header_len as usize, 0);
        }
        dib.extend_from_slice(after_header);
        dib.extend_from_slice(pixels);
        dib
    }

    /// Rows as BGR (24 bits, padded to a DWORD) or BGRA (32 bits).
    fn rows(rows: &[&[[u8; 4]]], bytes_per_pixel: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for row in rows {
            for [r, g, b, a] in row.iter().copied() {
                out.extend_from_slice(&[b, g, r, a][..bytes_per_pixel]);
            }
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }

    const BGRA_MASKS: [u32; 4] = [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000];

    // Secret markers: each one alone makes the content secret.

    #[test]
    fn exclude_from_monitor_present_is_secret() {
        let markers = Markers {
            exclude_from_monitor: true,
            ..Markers::default()
        };
        assert!(is_secret(&markers));
        assert_eq!(secret_with(markers), Pull::Unchanged(NotSent::Secret));
    }

    #[test]
    fn history_dword_zero_is_secret() {
        let markers = Markers {
            can_include_in_history: Some(vec![0; 4]),
            ..Markers::default()
        };
        assert!(is_secret(&markers));
        assert_eq!(secret_with(markers), Pull::Unchanged(NotSent::Secret));
    }

    #[test]
    fn cloud_dword_zero_is_secret() {
        let markers = Markers {
            can_upload_to_cloud: Some(vec![0; 4]),
            ..Markers::default()
        };
        assert!(is_secret(&markers));
        assert_eq!(secret_with(markers), Pull::Unchanged(NotSent::Secret));
    }

    #[test]
    fn viewer_ignore_present_is_secret() {
        let markers = Markers {
            viewer_ignore: true,
            ..Markers::default()
        };
        assert!(is_secret(&markers));
        assert_eq!(secret_with(markers), Pull::Unchanged(NotSent::Secret));
    }

    #[test]
    fn dword_markers_allowing_are_not_secret() {
        let markers = Markers {
            can_include_in_history: Some(vec![1, 0, 0, 0]),
            can_upload_to_cloud: Some(vec![1, 0, 0, 0, 0xcc, 0xcc]),
            ..Markers::default()
        };
        assert!(!is_secret(&markers));
        assert!(!is_secret(&Markers::default()));
        assert!(matches!(secret_with(markers), Pull::Send(_)));
    }

    #[test]
    fn unreadable_dword_marker_is_secret() {
        for data in [vec![], vec![1, 0]] {
            let markers = Markers {
                can_upload_to_cloud: Some(data),
                ..Markers::default()
            };
            assert!(is_secret(&markers));
        }
    }

    // Sequence number.

    #[test]
    fn unchanged_sequence_answers_unchanged() {
        assert_eq!(
            answer_pull(snapshot(7), Some(7)),
            Pull::Unchanged(NotSent::Unchanged)
        );
    }

    #[test]
    fn unchanged_sequence_wins_over_secret() {
        let markers = Markers {
            viewer_ignore: true,
            ..Markers::default()
        };
        let pull = answer_pull(
            Snapshot {
                markers,
                ..snapshot(7)
            },
            Some(7),
        );
        assert_eq!(pull, Pull::Unchanged(NotSent::Unchanged));
    }

    #[test]
    fn changed_sequence_or_nothing_set_sends() {
        let expected = Pull::Send(ClipboardContent::Text("hello".to_owned()));
        assert_eq!(answer_pull(snapshot(8), Some(7)), expected);
        assert_eq!(answer_pull(snapshot(8), None), expected);
    }

    // Content.

    #[test]
    fn text_is_sent_with_lf_line_endings() {
        let snapshot = Snapshot {
            text: Some("a\r\nb\rc\nd\r\n".to_owned()),
            ..snapshot(2)
        };
        assert_eq!(
            answer_pull(snapshot, None),
            Pull::Send(ClipboardContent::Text("a\nb\nc\nd\n".to_owned()))
        );
    }

    #[test]
    fn text_is_set_with_crlf_line_endings() {
        let Ok(Prepared::Text(text)) = prepare(ClipboardContent::Text("a\nb\r\nc\rd".to_owned()))
        else {
            panic!("expected text");
        };
        assert_eq!(text, "a\r\nb\r\nc\r\nd");
    }

    #[test]
    fn png_is_set_as_png_and_dib() {
        let png = png(&[&TOP, &BOTTOM]);
        let Ok(Prepared::Image { png: set_png, dib }) = prepare(ClipboardContent::Png(png.clone()))
        else {
            panic!("expected an image");
        };
        assert_eq!(set_png, png);
        assert_eq!(dib, png_to_dib(&png).unwrap());
    }

    #[test]
    fn invalid_png_is_not_set() {
        assert!(matches!(
            prepare(ClipboardContent::Png(b"not a png".to_vec())),
            Err(SetError::InvalidImage(_))
        ));
    }

    #[test]
    fn text_wins_over_image() {
        let snapshot = Snapshot {
            image: Some(RawImage::Png(vec![1, 2, 3])),
            ..snapshot(2)
        };
        assert_eq!(
            answer_pull(snapshot, None),
            Pull::Send(ClipboardContent::Text("hello".to_owned()))
        );
    }

    #[test]
    fn empty_text_leaves_room_for_the_image() {
        let snapshot = Snapshot {
            text: Some(String::new()),
            image: Some(RawImage::Png(vec![1, 2, 3])),
            ..snapshot(2)
        };
        assert_eq!(
            answer_pull(snapshot, None),
            Pull::Send(ClipboardContent::Png(vec![1, 2, 3]))
        );
    }

    #[test]
    fn dib_is_sent_as_png() {
        let dib = dib(
            40,
            (3, 2),
            24,
            0,
            0,
            [0; 4],
            &[],
            &rows(&[&BOTTOM, &TOP], 3),
        );
        let snapshot = Snapshot {
            text: None,
            image: Some(RawImage::Dib(dib)),
            ..snapshot(2)
        };
        let Pull::Send(ClipboardContent::Png(png)) = answer_pull(snapshot, None) else {
            panic!("expected a PNG");
        };
        assert_pixels(&png, &[&TOP, &BOTTOM]);
    }

    // A logon session where nothing was copied yet has sequence number 0: a value, not an error.
    #[test]
    fn a_fresh_session_with_nothing_copied_is_empty() {
        let fresh = Snapshot {
            text: None,
            ..snapshot(0)
        };
        assert_eq!(answer_pull(fresh, None), Pull::Unchanged(NotSent::Empty));
    }

    #[test]
    fn nothing_to_send_is_empty() {
        let none = Snapshot {
            text: None,
            ..snapshot(2)
        };
        assert_eq!(answer_pull(none, None), Pull::Unchanged(NotSent::Empty));
        let empty = Snapshot {
            text: Some(String::new()),
            ..snapshot(2)
        };
        assert_eq!(answer_pull(empty, None), Pull::Unchanged(NotSent::Empty));
        let bad_dib = Snapshot {
            text: None,
            image: Some(RawImage::Dib(vec![1, 2])),
            ..snapshot(2)
        };
        assert_eq!(answer_pull(bad_dib, None), Pull::Unchanged(NotSent::Empty));
    }

    #[test]
    fn too_large_is_not_sent() {
        let text = "x".repeat(MAX_CONTENT_LEN + 1);
        let too_large = Snapshot {
            text: Some(text),
            ..snapshot(2)
        };
        assert_eq!(
            answer_pull(too_large, None),
            Pull::Unchanged(NotSent::TooLarge(MAX_CONTENT_LEN + 1))
        );
        let at_limit = Snapshot {
            text: Some("x".repeat(MAX_CONTENT_LEN)),
            ..snapshot(2)
        };
        assert!(matches!(answer_pull(at_limit, None), Pull::Send(_)));
    }

    #[test]
    fn reasons_read_as_log_wording() {
        assert_eq!(NotSent::Unchanged.to_string(), "unchanged");
        assert_eq!(NotSent::Secret.to_string(), "secret");
        assert_eq!(NotSent::TooLarge(42).to_string(), "too large");
        assert_eq!(NotSent::Empty.to_string(), "empty");
    }

    #[test]
    fn debug_shows_no_content() {
        let snapshot = Snapshot {
            text: Some("hunter2".to_owned()),
            image: Some(RawImage::Png(b"hunter3".to_vec())),
            ..snapshot(2)
        };
        let debug = format!("{snapshot:?}");
        assert!(!debug.contains("hunter"), "{debug}");
    }

    // DIB to PNG.

    #[test]
    fn dib_24_bits_bottom_up() {
        // Width 3: 9 bytes per row, padded to 12.
        let dib = dib(
            40,
            (3, 2),
            24,
            0,
            0,
            [0; 4],
            &[],
            &rows(&[&BOTTOM, &TOP], 3),
        );
        assert_pixels(&dib_to_png(&dib).unwrap(), &[&TOP, &BOTTOM]);
    }

    #[test]
    fn dib_24_bits_top_down() {
        let dib = dib(
            40,
            (3, -2),
            24,
            0,
            0,
            [0; 4],
            &[],
            &rows(&[&TOP, &BOTTOM], 3),
        );
        assert_pixels(&dib_to_png(&dib).unwrap(), &[&TOP, &BOTTOM]);
    }

    #[test]
    fn dib_32_bits_rgb_ignores_the_reserved_byte() {
        // BI_RGB: the fourth byte is reserved, often 0. The image stays opaque.
        let transparent = |row: [[u8; 4]; 3]| row.map(|[r, g, b, _]| [r, g, b, 0]);
        let pixels = rows(&[&transparent(BOTTOM), &transparent(TOP)], 4);
        let dib = dib(40, (3, 2), 32, 0, 0, [0; 4], &[], &pixels);
        assert_pixels(&dib_to_png(&dib).unwrap(), &[&TOP, &BOTTOM]);
    }

    #[test]
    fn dib_32_bits_top_down() {
        let dib = dib(
            40,
            (3, -2),
            32,
            0,
            0,
            [0; 4],
            &[],
            &rows(&[&TOP, &BOTTOM], 4),
        );
        assert_pixels(&dib_to_png(&dib).unwrap(), &[&TOP, &BOTTOM]);
    }

    #[test]
    fn dib_info_header_bitfields_masks_follow_the_header() {
        let masks: Vec<u8> = BGRA_MASKS[..3]
            .iter()
            .flat_map(|mask| mask.to_le_bytes())
            .collect();
        let dib = dib(
            40,
            (3, 2),
            32,
            BI_BITFIELDS,
            0,
            [0; 4],
            &masks,
            &rows(&[&BOTTOM, &TOP], 4),
        );
        assert_pixels(&dib_to_png(&dib).unwrap(), &[&TOP, &BOTTOM]);
    }

    const HALF_RED: [u8; 4] = [255, 0, 0, 128];

    #[test]
    fn dibv5_bitfields_keeps_alpha() {
        let top = [HALF_RED, GREEN, BLUE];
        let pixels = rows(&[&BOTTOM, &top], 4);
        let dib = dib(124, (3, 2), 32, BI_BITFIELDS, 0, BGRA_MASKS, &[], &pixels);
        assert_pixels(&dib_to_png(&dib).unwrap(), &[&top, &BOTTOM]);
    }

    #[test]
    fn dibv5_bitfields_with_masks_repeated_after_the_header() {
        let top = [HALF_RED, GREEN, BLUE];
        let masks: Vec<u8> = BGRA_MASKS[..3]
            .iter()
            .flat_map(|mask| mask.to_le_bytes())
            .collect();
        let pixels = rows(&[&BOTTOM, &top], 4);
        let dib = dib(
            124,
            (3, 2),
            32,
            BI_BITFIELDS,
            0,
            BGRA_MASKS,
            &masks,
            &pixels,
        );
        assert_pixels(&dib_to_png(&dib).unwrap(), &[&top, &BOTTOM]);
    }

    #[test]
    fn dib_8_bits_with_color_table() {
        // Two colors; rows of 3 one-byte indexes, padded to 4.
        let table = [0, 0, 255, 0, 255, 0, 0, 0]; // BGRX: red, blue
        let pixels = [1, 0, 1, 0, 0, 1, 0, 0];
        let dib = dib(40, (3, 2), 8, 0, 2, [0; 4], &table, &pixels);
        assert_pixels(
            &dib_to_png(&dib).unwrap(),
            &[&[RED, BLUE, RED], &[BLUE, RED, BLUE]],
        );
    }

    #[test]
    fn truncated_dib_is_an_error() {
        assert!(dib_to_png(&[]).is_err());
        assert!(dib_to_png(&40u32.to_le_bytes()).is_err());
        let dib = dib(40, (3, 2), 8, 0, 200, [0; 4], &[], &[0; 8]);
        assert!(dib_to_png(&dib).is_err());
    }

    // PNG to DIB.

    fn png(rows: &[&[[u8; 4]]]) -> Vec<u8> {
        let image = RgbaImage::from_fn(rows[0].len() as u32, rows.len() as u32, |x, y| {
            Rgba(rows[y as usize][x as usize])
        });
        encode_png(&DynamicImage::ImageRgba8(image)).unwrap()
    }

    #[test]
    fn png_to_dib_writes_a_plain_bottom_up_dib() {
        let top = [HALF_RED, GREEN, BLUE];
        let dib = png_to_dib(&png(&[&top, &BOTTOM])).unwrap();
        assert_eq!(u32_at(&dib, 0), Some(40));
        assert_eq!(u32_at(&dib, 4), Some(3));
        assert_eq!(u32_at(&dib, 8), Some(2)); // positive: bottom-up
        assert_eq!(u16_at(&dib, 14), Some(32));
        assert_eq!(u32_at(&dib, 16), Some(0)); // BI_RGB
        assert_eq!(&dib[40..], rows(&[&BOTTOM, &top], 4));
    }

    #[test]
    fn png_dib_round_trip() {
        let png = png(&[&TOP, &BOTTOM]);
        let back = dib_to_png(&png_to_dib(&png).unwrap()).unwrap();
        assert_pixels(&back, &[&TOP, &BOTTOM]);
    }

    #[test]
    fn invalid_png_is_an_error() {
        assert!(png_to_dib(b"not a png").is_err());
        assert!(png_to_dib(&[]).is_err());
    }
}
