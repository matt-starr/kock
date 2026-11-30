use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use dispatch2::DispatchQueue;
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};

use crate::{ax, hover_view, model};

const PEEK_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct SavedState {
    // `(pid, window_ids)` for every window we minimized, grouped by pid so restoring only
    // queries `ax::windows_for_pid` once per app.
    windows: Vec<(i32, HashSet<u32>)>,
    // The app that was frontmost before Show Desktop ran, so restoring brings focus right
    // back where the user was working.
    previous_frontmost_pid: Option<i32>,
}

enum Mode {
    Idle,
    // Hovering over the Show Desktop button: windows are temporarily minimized and will
    // restore on mouse-exit unless the user clicks to lock them into `Toggled`.
    Peeking(SavedState),
    // Clicked ON: windows stay minimized after the pointer leaves, until clicked again or
    // the user manually unminimizes/opens a window.
    Toggled(SavedState),
}

thread_local! {
    static MODE: RefCell<Mode> = const { RefCell::new(Mode::Idle) };
    // Bumped on every enter, exit, or click so a pending 1s hover timer knows whether the
    // pointer is still on the same uninterrupted hover.
    static PEEK_GENERATION: Cell<u64> = const { Cell::new(0) };
}

fn cancel_pending_peek() -> u64 {
    PEEK_GENERATION.with(|g| {
        let next = g.get().wrapping_add(1);
        g.set(next);
        next
    })
}

pub fn is_active() -> bool {
    MODE.with(|m| matches!(*m.borrow(), Mode::Toggled(_)))
}

fn capture_visible_windows() -> Option<SavedState> {
    let mut by_pid: HashMap<i32, HashSet<u32>> = HashMap::new();
    let mut pid_order: Vec<i32> = Vec::new();
    for window in model::current() {
        if !window.minimized {
            by_pid
                .entry(window.pid)
                .or_insert_with(|| {
                    pid_order.push(window.pid);
                    HashSet::new()
                })
                .insert(window.window_id);
        }
    }

    if pid_order.is_empty() {
        return None;
    }

    let windows: Vec<(i32, HashSet<u32>)> = pid_order
        .into_iter()
        .filter_map(|pid| by_pid.remove(&pid).map(|ids| (pid, ids)))
        .collect();
    let previous_frontmost_pid = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|app| app.processIdentifier());

    Some(SavedState {
        windows,
        previous_frontmost_pid,
    })
}

fn minimize_saved(saved: SavedState) {
    model::run_on_ax_queue(move || {
        for (pid, window_ids) in saved.windows {
            for window in ax::windows_for_pid(pid) {
                if let Some(wid) = ax::window_id(window) {
                    if window_ids.contains(&wid) {
                        ax::set_minimized(window, true);
                    }
                }
                ax::release_window(window);
            }
        }
        DispatchQueue::main().exec_async(model::trigger_refresh_now);
    });
}

fn restore_saved(saved: SavedState) {
    model::run_on_ax_queue(move || {
        for (pid, window_ids) in saved.windows {
            for window in ax::windows_for_pid(pid) {
                if let Some(wid) = ax::window_id(window) {
                    if window_ids.contains(&wid) {
                        ax::set_minimized(window, false);
                    }
                }
                ax::release_window(window);
            }
        }
        if let Some(pid) = saved.previous_frontmost_pid {
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
                app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
            }
        }
        DispatchQueue::main().exec_async(model::trigger_refresh_now);
    });
}

/// Starts a 1-second timer to temporarily minimize all visible windows while the pointer
/// hovers over the Show Desktop button. No-op if already peeking or locked in `Toggled`.
pub fn peek_start() {
    let is_idle = MODE.with(|m| matches!(*m.borrow(), Mode::Idle));
    if !is_idle {
        return;
    }
    let generation = cancel_pending_peek();
    let _ = DispatchQueue::main().after(
        PEEK_DELAY
            .try_into()
            .expect("PEEK_DELAY fits in a DispatchTime delta"),
        move || {
            let still_current = PEEK_GENERATION.with(|g| g.get() == generation);
            let still_idle = MODE.with(|m| matches!(*m.borrow(), Mode::Idle));
            if !still_current || !still_idle {
                return;
            }
            let Some(saved) = capture_visible_windows() else {
                return;
            };
            hover_view::close_popup();
            MODE.with(|m| *m.borrow_mut() = Mode::Peeking(saved.clone()));
            minimize_saved(saved);
        },
    );
}

/// Cancels any pending hover timer and restores windows that were temporarily minimized by
/// hovering. No-op if the user clicked to lock `Toggled` mode or if we weren't peeking.
pub fn peek_end() {
    cancel_pending_peek();
    let saved = MODE.with(|m| {
        let mut mode = m.borrow_mut();
        match std::mem::replace(&mut *mode, Mode::Idle) {
            Mode::Peeking(saved) => Some(saved),
            other => {
                *mode = other;
                None
            }
        }
    });
    if let Some(saved) = saved {
        restore_saved(saved);
    }
}

/// Clears the toggled state when the user manually brings a window back or opens a new one,
/// matching KDE's behavior: once you're working in a window again, the next Show Desktop click
/// should hide everything rather than unexpectedly restoring the earlier set on top of it.
pub fn clear() {
    let was_toggled = MODE.with(|m| {
        let mut mode = m.borrow_mut();
        match std::mem::replace(&mut *mode, Mode::Idle) {
            Mode::Toggled(_) => true,
            other => {
                *mode = other;
                false
            }
        }
    });
    if was_toggled {
        crate::update_show_desktop_visual();
    }
}

/// KDE-style Show Desktop toggle:
/// - If currently peeking from hover, promotes the peek to `Toggled` (windows stay minimized
///   when the pointer leaves).
/// - If `Toggled`, restores the saved windows and returns to `Idle`.
/// - If `Idle`, minimizes all currently visible windows and enters `Toggled`.
pub fn toggle() {
    cancel_pending_peek();
    hover_view::close_popup();

    enum Action {
        None,
        Restore(SavedState),
        Minimize(SavedState),
    }

    let action = MODE.with(|m| {
        let mut mode = m.borrow_mut();
        match std::mem::replace(&mut *mode, Mode::Idle) {
            Mode::Peeking(saved) => {
                *mode = Mode::Toggled(saved);
                Action::None
            }
            Mode::Toggled(saved) => Action::Restore(saved),
            Mode::Idle => match capture_visible_windows() {
                Some(saved) => {
                    *mode = Mode::Toggled(saved.clone());
                    Action::Minimize(saved)
                }
                None => Action::None,
            },
        }
    });

    crate::update_show_desktop_visual();

    match action {
        Action::None => {}
        Action::Restore(saved) => restore_saved(saved),
        Action::Minimize(saved) => minimize_saved(saved),
    }
}
