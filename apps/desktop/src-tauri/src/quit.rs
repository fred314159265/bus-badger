//! Asking about unsaved work before the app closes.

use crate::log::append_desktop_log;
use crate::recovery;
use crate::state::DesktopState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

/// How long the frontend may take to react to a quit request. If it has not by the next
/// request, it is not going to: let the user out rather than trap them in a hung window.
pub(crate) const QUIT_ACK_TIMEOUT: Duration = Duration::from_secs(3);

/// Decides whether closing the app must first ask about unsaved work.
#[derive(Default)]
pub(crate) struct QuitGuard {
    /// Reported by the frontend whenever it changes.
    unsaved: AtomicBool,
    /// Every open tab is saved or was closed on purpose. Not simply `!unsaved`: when the UI
    /// is gone, there is nobody to ask, but nothing has been decided either.
    pub(crate) settled: AtomicBool,
    /// When the oldest quit request the frontend has not reacted to was made.
    unanswered_since: Mutex<Option<Instant>>,
}

impl QuitGuard {
    /// `None`: the UI has gone.
    pub(crate) fn report(&self, unsaved: Option<bool>) {
        self.unsaved.store(unsaved == Some(true), Ordering::Relaxed);
        self.settled.store(unsaved == Some(false), Ordering::Relaxed);
    }

    /// `true` when the frontend has to be asked, `false` when the app may close right away.
    pub(crate) fn must_ask(&self, now: Instant) -> bool {
        if !self.unsaved.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(mut since) = self.unanswered_since.lock() else {
            return false;
        };
        let first = *since.get_or_insert(now);
        now.saturating_duration_since(first) < QUIT_ACK_TIMEOUT
    }

    pub(crate) fn acknowledge(&self) {
        if let Ok(mut since) = self.unanswered_since.lock() {
            *since = None;
        }
    }
}

/// Ask the frontend about unsaved work if there is any. Returns `false` when there is
/// nothing to ask and the app is about to close.
pub(crate) fn ask_before_quit(app: &AppHandle) -> bool {
    let guard = app.state::<QuitGuard>();
    if guard.must_ask(Instant::now()) && app.emit("quit-requested", ()).is_ok() {
        return true;
    }
    if guard.settled.load(Ordering::Relaxed) {
        delete_backups_of_open_tabs(&app.state::<DesktopState>().recovery, Vec::new());
    }
    false
}

/// How long quitting may wait for the disk. Backups that are left are offered once more.
const BACKUP_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

/// The user has decided about every open tab, and the app is about to close.
fn delete_backups_of_open_tabs(recovery: &Arc<recovery::RecoveryStore>, open_tabs: Vec<String>) {
    let recovery = Arc::clone(recovery);
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        recovery.forget_open_tabs_and_quit(&open_tabs);
        let _ = done.send(());
    });
    let _ = finished.recv_timeout(BACKUP_CLEANUP_TIMEOUT);
}

#[tauri::command]
pub(crate) fn set_unsaved_work(guard: State<'_, QuitGuard>, unsaved: Option<bool>) {
    guard.report(unsaved);
}

/// The frontend is showing its quit confirmation.
#[tauri::command]
pub(crate) fn acknowledge_quit_request(guard: State<'_, QuitGuard>) {
    guard.acknowledge();
}

/// Close the app; the user has decided what happens to unsaved work in `open_tabs`. `None`: the
/// UI has not found out yet what an earlier one left behind, so all backups are kept.
#[tauri::command]
pub(crate) async fn confirm_quit(
    app: AppHandle,
    state: State<'_, DesktopState>,
    open_tabs: Option<Vec<String>>,
) -> Result<(), String> {
    append_desktop_log("INFO", "backend:quit", "quit confirmed");
    if let Some(open_tabs) = open_tabs {
        let recovery = Arc::clone(&state.recovery);
        let _ = tokio::task::spawn_blocking(move || {
            delete_backups_of_open_tabs(&recovery, open_tabs);
        })
        .await;
    }
    app.exit(0);
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) const QUIT_MENU_ID: &str = "bus-badger-quit";

/// The default menu with its Quit item replaced. The predefined one (Cmd+Q) terminates the
/// process without a close request, so unsaved work could not be asked about.
#[cfg(target_os = "macos")]
pub(crate) fn build_app_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem};
    let menu = Menu::default(app)?;
    if let Some(app_menu) = menu.items()?.first().and_then(|item| item.as_submenu().cloned()) {
        let last = app_menu.items()?.len().saturating_sub(1);
        app_menu.remove_at(last)?;
        app_menu.append(&MenuItem::with_id(
            app,
            QUIT_MENU_ID,
            format!("Quit {}", app.package_info().name),
            true,
            Some("Cmd+Q"),
        )?)?;
    }
    Ok(menu)
}
