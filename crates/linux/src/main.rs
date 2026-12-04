use std::path::PathBuf;
use std::process::ExitCode;

use passerelle::config::Config;
use passerelle::dbus::ZbusShell;
use passerelle::shell::Shell;
use passerelle::{agent, focus, mic, moonlight};
use tracing::{error, info, warn};

/// Exit status for a configuration error (EX_CONFIG): the systemd unit does not restart on it.
const EXIT_CONFIG: u8 = 78;

const USAGE: &str = "usage: passerelle [--config <path>]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut config_path = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => match args.next() {
                Some(path) => config_path = Some(PathBuf::from(path)),
                None => return usage_error(),
            },
            "--version" => {
                println!(
                    "passerelle {} (protocol {})",
                    env!("CARGO_PKG_VERSION"),
                    passerelle_proto::PROTOCOL_VERSION
                );
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ => return usage_error(),
        }
    }

    init_logging();
    let config = match config_path
        .map_or_else(Config::default_path, Ok)
        .and_then(|path| Config::load(&path))
    {
        Ok(config) => config,
        Err(err) => {
            error!("{err}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default();
    info!(
        "passerelle {} (protocol {}) on {hostname}",
        env!("CARGO_PKG_VERSION"),
        passerelle_proto::PROTOCOL_VERSION
    );

    let (shell, focus_reports) = match ZbusShell::connect().await {
        Ok(connected) => connected,
        Err(err) => {
            error!("cannot connect to the session bus: {err}");
            return ExitCode::FAILURE;
        }
    };
    let focused = match shell.focused_app().await {
        Ok(app) => focus::is_moonlight(&app, &config.moonlight_match),
        Err(err) => {
            warn!(
                "GNOME extension passerelle@phvn unreachable ({err}): Moonlight taken as not \
                 focused until the extension reports a change"
            );
            false
        }
    };
    let focus = focus::spawn_watch(focus_reports, config.moonlight_match.clone(), focused);
    let moonlight = moonlight::spawn_watch(config.moonlight_match.clone());
    // A current-thread runtime: the microphone command is started from the main thread, which
    // its PR_SET_PDEATHSIG is tied to (see `mic::Capture::start`).
    agent::run(
        config,
        hostname,
        shell,
        focus,
        moonlight,
        mic::default_command(),
    )
    .await;
    ExitCode::SUCCESS
}

fn usage_error() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

fn init_logging() {
    let builder = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .with_writer(std::io::stderr);
    // The journal stamps each line already.
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        builder.without_time().init();
    } else {
        builder.init();
    }
}
