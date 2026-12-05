//! `%APPDATA%\passerelle\config.toml`, written by the dotfiles.
//!
//! Mirrors `crates/linux/src/config.rs`, except that every key has a default.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Named pipe of Nebula's local `info` API (HTTP over the pipe).
pub const DEFAULT_NEBULA_INFO_PIPE: &str = r"\\.\pipe\ProtectedPrefix\Administrators\nebula-info";

/// The agent's configuration. See `docs/conception.md`, section « Configuration ».
///
/// Every key has a default, so a missing file means the defaults (see [`Config::load`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// TCP port to listen on, on the PC's Nebula address. Default 47210.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Nebula group a caller's certificate must carry. Default `linux`.
    #[serde(default = "default_allowed_group")]
    pub allowed_group: String,
    /// Executable names allowed to request the microphone, case-insensitive. Default
    /// `claude.exe`, Claude Code's voice mode.
    #[serde(default = "default_mic_allowlist")]
    pub mic_allowlist: Vec<String>,
    /// Recording device whose audio sessions are watched (substring of its name). Default
    /// `CABLE Output`.
    #[serde(default = "default_capture_device")]
    pub capture_device: String,
    /// Device the received audio plays into (substring of its name). Default `CABLE Input`.
    #[serde(default = "default_playback_device")]
    pub playback_device: String,
    /// Named pipe of Nebula's `info` API. Default [`DEFAULT_NEBULA_INFO_PIPE`].
    #[serde(default = "default_nebula_info_pipe")]
    pub nebula_info_pipe: String,
}

fn default_port() -> u16 {
    passerelle_proto::DEFAULT_PORT
}

fn default_allowed_group() -> String {
    "linux".into()
}

fn default_mic_allowlist() -> Vec<String> {
    vec!["claude.exe".into()]
}

fn default_capture_device() -> String {
    "CABLE Output".into()
}

fn default_playback_device() -> String {
    "CABLE Input".into()
}

fn default_nebula_info_pipe() -> String {
    DEFAULT_NEBULA_INFO_PIPE.into()
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: default_port(),
            allowed_group: default_allowed_group(),
            mic_allowlist: default_mic_allowlist(),
            capture_device: default_capture_device(),
            playback_device: default_playback_device(),
            nebula_info_pipe: default_nebula_info_pipe(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", path.display())]
    Unreadable { path: PathBuf, source: io::Error },
    #[error("invalid configuration in {}: {reason}", path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error("cannot locate the configuration: APPDATA is not set")]
    NoAppData,
}

impl Config {
    /// `%APPDATA%\passerelle\config.toml`.
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        let appdata = std::env::var_os("APPDATA")
            .filter(|dir| Path::new(dir).is_absolute())
            .ok_or(ConfigError::NoAppData)?;
        Ok(Path::new(&appdata).join("passerelle").join("config.toml"))
    }

    /// Reads and checks the file. A missing file gives [`Config::default`]; any other read
    /// error, or an invalid file, is a [`ConfigError`].
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(source) => {
                return Err(ConfigError::Unreadable {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        Config::parse(&text).map_err(|reason| ConfigError::Invalid {
            path: path.to_owned(),
            reason: reason.to_string(),
        })
    }

    /// Parses and checks a configuration text: unknown keys refused, no empty string, no
    /// string with surrounding spaces, port not 0, as on Linux.
    pub fn parse(text: &str) -> Result<Config, InvalidConfig> {
        let config: Config =
            toml::from_str(text).map_err(|err| InvalidConfig(err.message().to_owned()))?;
        let strings = [
            ("allowed_group", &config.allowed_group),
            ("capture_device", &config.capture_device),
            ("playback_device", &config.playback_device),
            ("nebula_info_pipe", &config.nebula_info_pipe),
        ]
        .into_iter()
        .chain(
            config
                .mic_allowlist
                .iter()
                .map(|name| ("mic_allowlist", name)),
        );
        for (key, value) in strings {
            if value.trim().is_empty() {
                return Err(InvalidConfig(format!("`{key}` must not be empty")));
            }
            if value.trim() != value {
                return Err(InvalidConfig(format!(
                    "`{key}` must not start or end with spaces: {value:?}"
                )));
            }
        }
        if config.port == 0 {
            return Err(InvalidConfig("`port` must not be 0".into()));
        }
        Ok(config)
    }
}

/// Why a configuration text is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidConfig(pub String);

impl fmt::Display for InvalidConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_configuration() {
        let config = Config::parse(
            r#"
            port = 47211
            allowed_group = "laptops"
            mic_allowlist = ["claude.exe", "code.exe"]
            capture_device = "Mic"
            playback_device = "Speakers"
            nebula_info_pipe = '\.\pipe\nebula-info'
            "#,
        )
        .unwrap();
        assert_eq!(
            config,
            Config {
                port: 47211,
                allowed_group: "laptops".into(),
                mic_allowlist: vec!["claude.exe".into(), "code.exe".into()],
                capture_device: "Mic".into(),
                playback_device: "Speakers".into(),
                nebula_info_pipe: r"\.\pipe\nebula-info".into(),
            }
        );
    }

    #[test]
    fn empty_text_gives_the_defaults() {
        let config = Config::parse("").unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.port, passerelle_proto::DEFAULT_PORT);
        assert_eq!(config.allowed_group, "linux");
        assert_eq!(config.mic_allowlist, ["claude.exe"]);
        assert_eq!(config.capture_device, "CABLE Output");
        assert_eq!(config.playback_device, "CABLE Input");
        assert_eq!(config.nebula_info_pipe, DEFAULT_NEBULA_INFO_PIPE);
    }

    #[test]
    fn unknown_key_is_refused() {
        let err = Config::parse("alowed_group = \"linux\"\n").unwrap_err();
        assert!(err.0.contains("alowed_group"), "{err}");
    }

    #[test]
    fn empty_values_are_refused() {
        let err = Config::parse("allowed_group = \"\"\n").unwrap_err();
        assert!(err.0.contains("allowed_group"), "{err}");
        let err = Config::parse("mic_allowlist = [\"\"]\n").unwrap_err();
        assert!(err.0.contains("mic_allowlist"), "{err}");
        let err = Config::parse("port = 0\n").unwrap_err();
        assert!(err.0.contains("port"), "{err}");
    }

    #[test]
    fn values_with_surrounding_spaces_are_refused() {
        let err = Config::parse("allowed_group = \"linux \"\n").unwrap_err();
        assert_eq!(
            err.0,
            "`allowed_group` must not start or end with spaces: \"linux \""
        );
    }

    #[test]
    fn missing_file_gives_the_defaults() {
        let path = std::env::temp_dir()
            .join(format!("passerelle-missing-{}", std::process::id()))
            .join("config.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
    }

    #[test]
    fn invalid_file_is_a_configuration_error() {
        let path =
            std::env::temp_dir().join(format!("passerelle-test-{}.toml", std::process::id()));
        std::fs::write(&path, "port = 0\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(err, ConfigError::Invalid { .. }), "{err}");
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err}"
        );
    }
}
