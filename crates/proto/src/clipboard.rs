use sha2::{Digest, Sha256};

use crate::Error;

const KIND_TEXT: u8 = 0x01;
const KIND_PNG: u8 = 0x02;

/// Clipboard content as it travels in `ClipboardData`.
#[derive(Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    /// UTF-8 text. Senders put it through [`normalize_text`] first: LF on the wire.
    Text(String),
    /// A PNG image. Not validated here: the receiver decodes it before use.
    Png(Vec<u8>),
}

// Content never goes to logs: Debug shows the kind and size only.
impl std::fmt::Debug for ClipboardContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}({} bytes)", self.kind_name(), self.len())
    }
}

/// SHA-256 of a normalized clipboard content, kind included.
pub type Fingerprint = [u8; 32];

impl ClipboardContent {
    pub(crate) fn from_wire(kind: u8, content: &[u8]) -> Result<Self, Error> {
        match kind {
            KIND_TEXT => String::from_utf8(content.to_vec())
                .map(ClipboardContent::Text)
                .map_err(|err| Error::InvalidPayload {
                    message: "ClipboardData",
                    reason: format!("text is not UTF-8: {}", err.utf8_error()),
                }),
            KIND_PNG => Ok(ClipboardContent::Png(content.to_vec())),
            other => Err(Error::InvalidPayload {
                message: "ClipboardData",
                reason: format!("unknown kind 0x{other:02x}"),
            }),
        }
    }

    pub(crate) fn kind_byte(&self) -> u8 {
        match self {
            ClipboardContent::Text(_) => KIND_TEXT,
            ClipboardContent::Png(_) => KIND_PNG,
        }
    }

    /// `"text"` or `"png"`, for logs.
    pub fn kind_name(&self) -> &'static str {
        match self {
            ClipboardContent::Text(_) => "text",
            ClipboardContent::Png(_) => "png",
        }
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            ClipboardContent::Text(text) => text.as_bytes(),
            ClipboardContent::Png(png) => png,
        }
    }

    /// Size in bytes, as it goes on the wire.
    pub fn len(&self) -> usize {
        self.bytes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes().is_empty()
    }

    /// Fingerprint of the normalized content: text with LF line endings, PNG as is.
    /// Both agents compare it to the last synchronized content.
    pub fn fingerprint(&self) -> Fingerprint {
        let mut hasher = Sha256::new();
        hasher.update([self.kind_byte()]);
        match self {
            ClipboardContent::Text(text) => hasher.update(normalize_text(text).as_bytes()),
            ClipboardContent::Png(png) => hasher.update(png),
        }
        hasher.finalize().into()
    }
}

/// Line endings as they go on the wire and into the Linux clipboard: CRLF and lone CR become LF.
pub fn normalize_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Line endings as Windows expects them in its clipboard: every line ending becomes CRLF.
pub fn to_crlf(text: &str) -> String {
    normalize_text(text).replace('\n', "\r\n")
}
