//! `~/.config/passerelle/config.toml`, written by the dotfiles.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The agent's configuration. See `docs/conception.md`, section « Configuration ».
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Nebula address of the Windows PC.
    pub peer: String,
    /// Name the Windows agent must announce in its `Hello`, compared without case.
    pub peer_name: String,
    /// TCP port of the Windows agent.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Case-insensitive substring that identifies Moonlight, both in the focused window
    /// (`<app id>|<wm class>`) and in process names.
    #[serde(default = "default_moonlight_match")]
    pub moonlight_match: String,
}

fn default_port() -> u16 {
    passerelle_proto::DEFAULT_PORT
}

fn default_moonlight_match() -> String {
    "moonlight".into()
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "no configuration file at {}: create it with at least `peer` and `peer_name` \
         (see docs/conception.md, section Configuration)",
        .0.display()
    )]
    Missing(PathBuf),
    #[error("cannot read {}: {source}", path.display())]
    Unreadable { path: PathBuf, source: io::Error },
    #[error("invalid configuration in {}: {reason}", path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error("cannot locate the configuration: neither XDG_CONFIG_HOME nor HOME is set")]
    NoHome,
}

impl Config {
    /// `$XDG_CONFIG_HOME/passerelle/config.toml`, or `~/.config/passerelle/config.toml`.
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        let base = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(dir) if Path::new(&dir).is_absolute() => PathBuf::from(dir),
            _ => {
                let home = std::env::var_os("HOME")
                    .filter(|home| !home.is_empty())
                    .ok_or(ConfigError::NoHome)?;
                Path::new(&home).join(".config")
            }
        };
        Ok(base.join("passerelle").join("config.toml"))
    }

    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                ConfigError::Missing(path.to_owned())
            } else {
                ConfigError::Unreadable {
                    path: path.to_owned(),
                    source,
                }
            }
        })?;
        Config::parse(&text).map_err(|reason| ConfigError::Invalid {
            path: path.to_owned(),
            reason: reason.to_string(),
        })
    }

    pub fn parse(text: &str) -> Result<Config, InvalidConfig> {
        let config: Config =
            toml::from_str(text).map_err(|err| InvalidConfig(err.message().to_owned()))?;
        for (key, value) in [
            ("peer", &config.peer),
            ("peer_name", &config.peer_name),
            ("moonlight_match", &config.moonlight_match),
        ] {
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
            peer = "10.42.0.3"
            peer_name = "payangar-pc"
            port = 47211
            moonlight_match = "Moonlight"
            "#,
        )
        .unwrap();
        assert_eq!(
            config,
            Config {
                peer: "10.42.0.3".into(),
                peer_name: "payangar-pc".into(),
                port: 47211,
                moonlight_match: "Moonlight".into(),
            }
        );
    }

    #[test]
    fn port_and_match_have_defaults() {
        let config = Config::parse("peer = \"10.42.0.3\"\npeer_name = \"pc\"\n").unwrap();
        assert_eq!(config.port, passerelle_proto::DEFAULT_PORT);
        assert_eq!(config.moonlight_match, "moonlight");
    }

    #[test]
    fn missing_key_is_named() {
        let err = Config::parse("peer = \"10.42.0.3\"\n").unwrap_err();
        assert!(err.0.contains("peer_name"), "{err}");
    }

    #[test]
    fn unknown_key_is_refused() {
        let err = Config::parse("peer = \"a\"\npeer_name = \"b\"\npeeer = \"c\"\n").unwrap_err();
        assert!(err.0.contains("peeer"), "{err}");
    }

    #[test]
    fn empty_values_are_refused() {
        let err = Config::parse("peer = \"\"\npeer_name = \"b\"\n").unwrap_err();
        assert!(err.0.contains("peer"), "{err}");
        let err = Config::parse("peer = \"a\"\npeer_name = \"b\"\nport = 0\n").unwrap_err();
        assert!(err.0.contains("port"), "{err}");
    }

    #[test]
    fn values_with_surrounding_spaces_are_refused() {
        let err = Config::parse("peer = \" 10.42.0.3\"\npeer_name = \"b\"\n").unwrap_err();
        assert_eq!(
            err.0,
            "`peer` must not start or end with spaces: \" 10.42.0.3\""
        );
        let err = Config::parse("peer = \"a\"\npeer_name = \"pc \"\n").unwrap_err();
        assert!(err.0.contains("peer_name"), "{err}");
    }

    #[test]
    fn invalid_file_is_a_configuration_error() {
        let path =
            std::env::temp_dir().join(format!("passerelle-test-{}.toml", std::process::id()));
        std::fs::write(&path, "peer = \"10.42.0.3 \"\npeer_name = \"pc\"\n").unwrap();
        let err = Config::load(&path).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(err, ConfigError::Invalid { .. }), "{err}");
        assert!(
            err.to_string()
                .contains("must not start or end with spaces"),
            "{err}"
        );
    }

    #[test]
    fn missing_file_says_where() {
        let path = Path::new("/nonexistent/passerelle/config.toml");
        let err = Config::load(path).unwrap_err();
        assert!(matches!(err, ConfigError::Missing(_)));
        assert!(
            err.to_string()
                .contains("/nonexistent/passerelle/config.toml")
        );
    }
}
