//! Where the agent's `tracing` events go: the Windows Event Log (Application log, source
//! [`EVENT_SOURCE`]), or stderr for development.
//!
//! The Event Log side is a small `tracing_subscriber::Layer` of ours that formats each event
//! (message and fields) and hands it to `eventlog::EventLog`, through its `log::Log`
//! implementation, as a `log::Record`. `eventlog` embeds the message resource in the
//! executable; [`register_event_source`] points the source's `EventMessageFile` at the
//! current executable. Without registration, `RegisterEventSourceW` still opens the source
//! (checked on this machine): events land in the Application log, and Event Viewer prefixes
//! them with "The description for Event ID ... cannot be found".
//!
//! Events are decisions only, never content (see `CLAUDE.md`).

use std::fmt::{self, Write as _};

use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::util::SubscriberInitExt as _;

/// Event source name in the Application log.
pub const EVENT_SOURCE: &str = "passerelle";

/// Where logs go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// The Event Log: the agent runs without a console.
    EventLog,
    /// stderr, for development (`--stderr`). The executable has no console of its own:
    /// stderr shows only when redirected or piped, as under `cargo run`.
    Stderr,
}

/// Installs the global subscriber, level INFO. Never fails: when the Event Log cannot be
/// opened, events go nowhere rather than stopping the agent.
pub fn init(destination: Destination) {
    match destination {
        Destination::Stderr => {
            let _ = tracing_subscriber::fmt()
                .with_max_level(Level::INFO)
                .with_target(false)
                .with_writer(std::io::stderr)
                .try_init();
        }
        Destination::EventLog => {
            let layer = eventlog::EventLog::new(EVENT_SOURCE, log::Level::Info)
                .ok()
                .map(LogLayer);
            let _ = tracing_subscriber::registry()
                .with(LevelFilter::INFO)
                .with(layer)
                .try_init();
        }
    }
}

/// Registers [`EVENT_SOURCE`] in the Application log with this executable as its message
/// file (`eventlog::register`). Needs administrator rights, once, from the installed
/// executable's final path: the installer runs `passerelle.exe --register-event-source`
/// elevated.
pub fn register_event_source() -> Result<(), eventlog::Error> {
    eventlog::register(EVENT_SOURCE)
}

/// Hands each event to a `log::Log` as one record: the message, then its fields.
struct LogLayer<L>(L);

impl<S: Subscriber, L: log::Log + 'static> Layer<S> for LogLayer<L> {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut text = Text::default();
        event.record(&mut text);
        let metadata = event.metadata();
        let level = match *metadata.level() {
            Level::ERROR => log::Level::Error,
            Level::WARN => log::Level::Warn,
            Level::INFO => log::Level::Info,
            Level::DEBUG => log::Level::Debug,
            Level::TRACE => log::Level::Trace,
        };
        self.0.log(
            &log::Record::builder()
                .args(format_args!("{}{}", text.message, text.fields))
                .level(level)
                .target(metadata.target())
                .build(),
        );
    }
}

/// An event's text, as the stderr formatter writes it without colours.
#[derive(Default)]
struct Text {
    message: String,
    fields: String,
}

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Records(Arc<Mutex<Vec<(log::Level, String)>>>);

    impl log::Log for Records {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            let entry = (record.level(), record.args().to_string());
            self.0.lock().unwrap().push(entry);
        }
        fn flush(&self) {}
    }

    #[test]
    fn events_become_records_with_their_fields() {
        let records = Records::default();
        let subscriber = tracing_subscriber::registry()
            .with(LevelFilter::INFO)
            .with(LogLayer(records.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("clipboard sent (text, {} bytes)", 42);
            tracing::warn!(peer = "10.42.0.2", "connection refused");
            tracing::debug!("below the level");
        });
        assert_eq!(
            *records.0.lock().unwrap(),
            [
                (
                    log::Level::Info,
                    "clipboard sent (text, 42 bytes)".to_owned()
                ),
                (
                    log::Level::Warn,
                    "connection refused peer=\"10.42.0.2\"".to_owned()
                ),
            ]
        );
    }
}
