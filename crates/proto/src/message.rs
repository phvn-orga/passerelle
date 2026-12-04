use serde::{Deserialize, Serialize};

use crate::{
    ClipboardContent, Error, MAX_CONTENT_LEN, MAX_FRAME_LEN, MIC_FRAME_BYTES, PROTOCOL_VERSION,
    normalize_text,
};

/// Message type bytes, as listed in `docs/protocole.md`.
pub mod message_type {
    pub const HELLO: u8 = 0x01;
    pub const PING: u8 = 0x02;
    pub const PONG: u8 = 0x03;
    pub const MIC_DEMAND: u8 = 0x10;
    pub const MIC_AUDIO: u8 = 0x11;
    pub const MIC_STOP: u8 = 0x12;
    pub const CLIPBOARD_DATA: u8 = 0x20;
    pub const CLIPBOARD_PULL: u8 = 0x21;
    pub const CLIPBOARD_UNCHANGED: u8 = 0x22;
}

use message_type as t;

/// Which agent sent a `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Linux,
    Windows,
}

/// First message on each side of a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub role: Role,
    pub name: String,
}

/// Why a received `Hello` is refused. The message is meant for the agent's log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HelloError {
    #[error("peer speaks protocol version {theirs}, this agent speaks {ours}: update both agents")]
    Version { ours: u32, theirs: u32 },
    #[error("peer announces role {got:?}, expected {expected:?}")]
    Role { expected: Role, got: Role },
    #[error("peer announces name {got:?}, configuration expects {expected:?}")]
    Name { expected: String, got: String },
}

impl Hello {
    /// The `Hello` this agent sends.
    pub fn new(role: Role, name: impl Into<String>) -> Self {
        Hello {
            version: PROTOCOL_VERSION,
            role,
            name: name.into(),
        }
    }

    /// Checks the peer's `Hello`: same version, expected role and, when given, expected name.
    /// Host names compare without case: Windows reports its computer name in uppercase.
    pub fn check(
        &self,
        expected_role: Role,
        expected_name: Option<&str>,
    ) -> Result<(), HelloError> {
        if self.version != PROTOCOL_VERSION {
            return Err(HelloError::Version {
                ours: PROTOCOL_VERSION,
                theirs: self.version,
            });
        }
        if self.role != expected_role {
            return Err(HelloError::Role {
                expected: expected_role,
                got: self.role,
            });
        }
        if let Some(expected) = expected_name
            && !self.name.eq_ignore_ascii_case(expected)
        {
            return Err(HelloError::Name {
                expected: expected.to_owned(),
                got: self.name.clone(),
            });
        }
        Ok(())
    }
}

/// Windows tells Linux whether an allowed program records on the virtual microphone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicDemand {
    pub active: bool,
    pub process: Option<String>,
}

/// One protocol message.
#[derive(Clone, PartialEq, Eq)]
pub enum Message {
    Hello(Hello),
    Ping,
    Pong,
    MicDemand(MicDemand),
    /// Exactly [`MIC_FRAME_BYTES`] of PCM s16le, 48 kHz, mono.
    MicAudio(Vec<u8>),
    MicStop,
    ClipboardData(ClipboardContent),
    ClipboardPull,
    ClipboardUnchanged,
}

// Content never goes to logs: audio and clipboard show their size only.
impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Message::Hello(hello) => write!(f, "Hello({hello:?})"),
            Message::MicDemand(demand) => write!(f, "MicDemand({demand:?})"),
            Message::MicAudio(pcm) => write!(f, "MicAudio({} bytes)", pcm.len()),
            Message::ClipboardData(content) => write!(f, "ClipboardData({content:?})"),
            other => f.write_str(other.name()),
        }
    }
}

impl Message {
    /// Name used in logs and errors. Never includes content.
    pub fn name(&self) -> &'static str {
        match self {
            Message::Hello(_) => "Hello",
            Message::Ping => "Ping",
            Message::Pong => "Pong",
            Message::MicDemand(_) => "MicDemand",
            Message::MicAudio(_) => "MicAudio",
            Message::MicStop => "MicStop",
            Message::ClipboardData(_) => "ClipboardData",
            Message::ClipboardPull => "ClipboardPull",
            Message::ClipboardUnchanged => "ClipboardUnchanged",
        }
    }

    pub fn type_byte(&self) -> u8 {
        match self {
            Message::Hello(_) => t::HELLO,
            Message::Ping => t::PING,
            Message::Pong => t::PONG,
            Message::MicDemand(_) => t::MIC_DEMAND,
            Message::MicAudio(_) => t::MIC_AUDIO,
            Message::MicStop => t::MIC_STOP,
            Message::ClipboardData(_) => t::CLIPBOARD_DATA,
            Message::ClipboardPull => t::CLIPBOARD_PULL,
            Message::ClipboardUnchanged => t::CLIPBOARD_UNCHANGED,
        }
    }

    /// Encodes the whole frame: length, type and payload.
    ///
    /// Refuses what the peer would refuse: clipboard content over [`MAX_CONTENT_LEN`],
    /// a `MicAudio` that is not exactly one 20 ms frame.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let mut frame = vec![0u8; 4];
        frame.push(self.type_byte());
        match self {
            Message::Hello(hello) => frame.extend(json(hello)),
            Message::MicDemand(demand) => frame.extend(json(demand)),
            Message::MicAudio(pcm) => frame.extend_from_slice(pcm),
            Message::ClipboardData(content) => {
                frame.push(content.kind_byte());
                match content {
                    // The spec puts text on the wire with LF line endings, whatever the sender passed.
                    ClipboardContent::Text(text) => {
                        frame.extend_from_slice(normalize_text(text).as_bytes())
                    }
                    ClipboardContent::Png(png) => frame.extend_from_slice(png),
                }
            }
            Message::Ping
            | Message::Pong
            | Message::MicStop
            | Message::ClipboardPull
            | Message::ClipboardUnchanged => {}
        }
        let len = frame.len() - 4;
        if len > MAX_FRAME_LEN {
            return Err(Error::FrameTooLong(len));
        }
        frame[..4].copy_from_slice(&(len as u32).to_be_bytes());
        Ok(frame)
    }

    /// Decodes a frame body: its type byte and its payload.
    pub fn decode(type_byte: u8, payload: &[u8]) -> Result<Message, Error> {
        let message = match type_byte {
            t::HELLO => Message::Hello(from_json("Hello", payload).map_err(|err| {
                // A peer on another version may have changed the Hello shape: say so
                // rather than reporting an unreadable payload.
                match serde_json::from_slice::<serde_json::Value>(payload)
                    .ok()
                    .and_then(|value| value.get("version")?.as_u64())
                {
                    Some(theirs) if theirs != u64::from(PROTOCOL_VERSION) => {
                        Error::InvalidPayload {
                            message: "Hello",
                            reason: format!(
                                "peer speaks protocol version {theirs}, this agent speaks \
                                 {PROTOCOL_VERSION}: update both agents"
                            ),
                        }
                    }
                    _ => err,
                }
            })?),
            t::PING => empty(payload, Message::Ping)?,
            t::PONG => empty(payload, Message::Pong)?,
            t::MIC_DEMAND => Message::MicDemand(from_json("MicDemand", payload)?),
            t::MIC_AUDIO => Message::MicAudio(payload.to_vec()),
            t::MIC_STOP => empty(payload, Message::MicStop)?,
            t::CLIPBOARD_DATA => {
                let (&kind, content) =
                    payload.split_first().ok_or_else(|| Error::InvalidPayload {
                        message: "ClipboardData",
                        reason: "missing kind byte".into(),
                    })?;
                Message::ClipboardData(ClipboardContent::from_wire(kind, content)?)
            }
            t::CLIPBOARD_PULL => empty(payload, Message::ClipboardPull)?,
            t::CLIPBOARD_UNCHANGED => empty(payload, Message::ClipboardUnchanged)?,
            other => return Err(Error::UnknownType(other)),
        };
        message.validate()?;
        Ok(message)
    }

    fn validate(&self) -> Result<(), Error> {
        match self {
            Message::MicAudio(pcm) if pcm.len() != MIC_FRAME_BYTES => Err(Error::InvalidPayload {
                message: "MicAudio",
                reason: format!("{} bytes, expected {MIC_FRAME_BYTES}", pcm.len()),
            }),
            Message::ClipboardData(content) if content.len() > MAX_CONTENT_LEN => {
                Err(Error::InvalidPayload {
                    message: "ClipboardData",
                    reason: format!("{} bytes, maximum is {MAX_CONTENT_LEN}", content.len()),
                })
            }
            _ => Ok(()),
        }
    }
}

fn json<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("protocol structs always serialize")
}

fn from_json<T: for<'de> Deserialize<'de>>(
    message: &'static str,
    payload: &[u8],
) -> Result<T, Error> {
    serde_json::from_slice(payload).map_err(|err| Error::InvalidPayload {
        message,
        reason: err.to_string(),
    })
}

fn empty(payload: &[u8], message: Message) -> Result<Message, Error> {
    if payload.is_empty() {
        Ok(message)
    } else {
        Err(Error::InvalidPayload {
            message: message.name(),
            reason: format!("expected an empty payload, got {} bytes", payload.len()),
        })
    }
}
