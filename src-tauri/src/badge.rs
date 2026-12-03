//! The unread number on the Dock icon. It follows the same events the windows
//! do: whatever changes mail or accounts already announces itself there.

use std::sync::Arc;

use tauri::{AppHandle, Listener, Manager};
use tokio::sync::Notify;

use crate::state::AppState;
use crate::storage;

/// What the badge shows: nothing at all rather than a zero.
fn label(unread: i64) -> Option<i64> {
    (unread > 0).then_some(unread)
}

/// Spawned once at startup, after the main window exists.
pub fn spawn(app: AppHandle) {
    let changed = Arc::new(Notify::new());
    // why listen instead of a call at each write: sync, the message actions,
    // the MCP tools and account removal all emit these already, so a new
    // writer cannot forget the badge.
    for event in ["messages-changed", "accounts-changed"] {
        let changed = Arc::clone(&changed);
        app.listen_any(event, move |_| changed.notify_one());
    }
    tauri::async_runtime::spawn(async move {
        loop {
            update(&app).await;
            // why Notify: it stores at most one wake-up, so a burst of events
            // (a backfill) collapses into a single recount.
            changed.notified().await;
        }
    });
}

async fn update(app: &AppHandle) {
    let state = app.state::<AppState>();
    let unread = match storage::messages::unread_inbox_count(&state.pool).await {
        Ok(unread) => unread,
        Err(err) => {
            eprintln!("dock badge could not count unread mail: {err}");
            return;
        }
    };
    // why any window: the badge belongs to the app, but Tauri sets it through
    // a window — and the main one may be closed while a draft stays open.
    if let Some(window) = app.webview_windows().into_values().next() {
        if let Err(err) = window.set_badge_count(label(unread)) {
            eprintln!("dock badge failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::label;

    #[test]
    fn an_empty_inbox_shows_no_badge() {
        assert_eq!(label(0), None);
        assert_eq!(label(1), Some(1));
        assert_eq!(label(1234), Some(1234));
    }
}
