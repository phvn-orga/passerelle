//! "Moonlight has the focus", the single trigger of every exchange.

use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tracing::{debug, info};

/// Focus changes closer than this count once: only the state that holds afterwards matters.
pub const DEBOUNCE: Duration = Duration::from_millis(250);

/// Whether a focused window (`<app id>|<wm class>`) belongs to Moonlight.
pub fn is_moonlight(app: &str, pattern: &str) -> bool {
    app.to_lowercase().contains(&pattern.to_lowercase())
}

/// Turns raw focus reports into a debounced "Moonlight has the focus" state.
///
/// A report starts a 250 ms wait, and every further report restarts it; the state is taken
/// from the last report once the wait runs out. Hovering GNOME's overview and coming back to
/// Moonlight within that time changes nothing.
pub fn spawn_watch(
    mut reports: mpsc::Receiver<String>,
    pattern: String,
    initial: bool,
) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(initial);
    tokio::spawn(async move {
        let mut pending: Option<bool> = None;
        loop {
            let report = match pending {
                None => reports.recv().await,
                Some(state) => match timeout(DEBOUNCE, reports.recv()).await {
                    Ok(report) => report,
                    Err(_) => {
                        settle(&tx, state);
                        pending = None;
                        continue;
                    }
                },
            };
            let Some(app) = report else {
                if let Some(state) = pending {
                    settle(&tx, state);
                }
                return;
            };
            let focused = is_moonlight(&app, &pattern);
            debug!(focused, "focus report");
            pending = Some(focused);
        }
    });
    rx
}

fn settle(tx: &watch::Sender<bool>, focused: bool) {
    tx.send_if_modified(|current| {
        if *current == focused {
            return false;
        }
        *current = focused;
        if focused {
            info!("Moonlight has the focus");
        } else {
            info!("Moonlight lost the focus");
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_moonlight_windows_match() {
        // The home window runs under XWayland, the stream under Wayland.
        assert!(is_moonlight("window:12|Moonlight", "moonlight"));
        assert!(is_moonlight(
            "com.moonlight_stream.Moonlight.desktop|com.moonlight_stream.Moonlight",
            "moonlight"
        ));
        assert!(!is_moonlight(
            "org.gnome.Ptyxis.desktop|org.gnome.Ptyxis",
            "moonlight"
        ));
        assert!(!is_moonlight("", "moonlight"));
    }

    #[tokio::test(start_paused = true)]
    async fn quick_back_and_forth_counts_once() {
        let (tx, rx) = mpsc::channel(8);
        let mut state = spawn_watch(rx, "moonlight".into(), true);

        tx.send(String::new()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        tx.send("window:3|Moonlight".into()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!state.has_changed().unwrap());
        assert!(*state.borrow());

        tx.send("org.gnome.Nautilus.desktop|org.gnome.Nautilus".into())
            .await
            .unwrap();
        let start = tokio::time::Instant::now();
        state.changed().await.unwrap();
        assert!(!*state.borrow());
        assert_eq!(start.elapsed(), DEBOUNCE);
    }
}
