//! passerelle agent for the Windows PC.
//!
//! The crate is a workspace member on every OS, but its code and its
//! dependencies only exist on Windows: elsewhere it builds to a stub, so that
//! `cargo test --workspace` on Linux compiles nothing Windows-specific.
//!
//! On Windows the executable has no console: the logon task starts it without a window.
//! Logs go to the Event Log; `--stderr` sends them to stderr, which shows only when
//! redirected or piped (as under `cargo run`).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    agent::main()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("passerelle-windows only runs on Windows");
    std::process::exit(1);
}

#[cfg(windows)]
mod agent {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::Arc;

    use passerelle_windows::clipboard::WindowsClipboard;
    use passerelle_windows::config::Config;
    use passerelle_windows::default_mic;
    use passerelle_windows::instance::{self, InstanceError};
    use passerelle_windows::logging::{self, Destination};
    use passerelle_windows::mic;
    use passerelle_windows::nebula::{self, InfoApi};
    use passerelle_windows::playback::WasapiSpeaker;
    use passerelle_windows::server;
    use tokio::net::TcpListener;
    use tracing::{error, info, warn};

    const USAGE: &str =
        "usage: passerelle [--config <path>] [--stderr] | --register-event-source | --version";

    pub fn main() -> ExitCode {
        let mut args = std::env::args().skip(1);
        let mut config_path = None;
        let mut destination = Destination::EventLog;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--config" => match args.next() {
                    Some(path) => config_path = Some(PathBuf::from(path)),
                    None => return usage_error(),
                },
                "--stderr" => destination = Destination::Stderr,
                "--register-event-source" => {
                    // Run elevated, once, by the installer.
                    return match logging::register_event_source() {
                        Ok(()) => ExitCode::SUCCESS,
                        Err(err) => {
                            // eventlog's Display leaves out the OS error, kept as source.
                            let cause = std::error::Error::source(&err)
                                .map(|cause| format!(": {cause}"))
                                .unwrap_or_default();
                            eprintln!("cannot register the event source: {err}{cause}");
                            ExitCode::FAILURE
                        }
                    };
                }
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

        logging::init(destination);
        let _lock = match instance::default_path().and_then(|path| instance::acquire(&path)) {
            Ok(lock) => lock,
            Err(InstanceError::AlreadyRunning) => {
                info!("another passerelle agent already runs in this session: exiting");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                error!("{err}");
                return ExitCode::FAILURE;
            }
        };
        let config = match config_path
            .map_or_else(Config::default_path, Ok)
            .and_then(|path| Config::load(&path))
        {
            Ok(config) => config,
            Err(err) => {
                error!("{err}");
                return ExitCode::FAILURE;
            }
        };
        let name = std::env::var("COMPUTERNAME").unwrap_or_default();
        info!(
            "passerelle {} (protocol {}) on {name}",
            env!("CARGO_PKG_VERSION"),
            passerelle_proto::PROTOCOL_VERSION
        );

        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(err) => {
                error!("cannot start the async runtime: {err}");
                return ExitCode::FAILURE;
            }
        };
        runtime.block_on(run(config, name))
    }

    /// Never returns: nothing restarts the agent before the next logon, so a listener that
    /// fails (Nebula restarted, its address gone) is replaced by a new one.
    async fn run(config: Config, name: String) -> ExitCode {
        let api = InfoApi::new(config.nebula_info_pipe.clone());
        let clipboard = Arc::new(WindowsClipboard::new());
        let speaker = Arc::new(WasapiSpeaker::new(config.playback_device.clone()));
        // Kept for the whole process: the watcher stops once every receiver is dropped.
        let demand = mic::spawn_watch(config.capture_device.clone(), config.mic_allowlist.clone());
        // Restores the default microphone left switched by a previous run, if any.
        let presence = default_mic::spawn(config.capture_device.clone());
        loop {
            // Nebula may answer before its address is usable: retry the bind as the identity.
            let mut delay = nebula::RETRY_MIN;
            let (listener, addr) = loop {
                let addr = api.wait_own_addr().await;
                match TcpListener::bind((addr, config.port)).await {
                    Ok(listener) => break (listener, addr),
                    Err(err) => warn!(
                        "cannot listen on {addr}:{}: {err}: retrying in {}s",
                        config.port,
                        delay.as_secs()
                    ),
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(nebula::RETRY_MAX);
            };
            info!("listening on {addr}:{}", config.port);
            let err = server::serve(
                listener,
                api.clone(),
                config.allowed_group.clone(),
                Arc::clone(&clipboard),
                Arc::clone(&speaker),
                demand.clone(),
                name.clone(),
                presence.clone(),
            )
            .await;
            error!("cannot accept connections on {addr}:{}: {err}", config.port);
            tokio::time::sleep(nebula::RETRY_MIN).await;
        }
    }

    fn usage_error() -> ExitCode {
        eprintln!("{USAGE}");
        ExitCode::from(2)
    }
}
