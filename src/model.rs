use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::Duration;

use accessibility_sys::{
    AXObserverAddNotification, AXObserverCreate, AXObserverGetRunLoopSource, AXObserverRef,
    AXUIElementCreateApplication, AXUIElementRef, kAXApplicationActivatedNotification,
    kAXErrorSuccess, kAXFocusedWindowChangedNotification, kAXTitleChangedNotification,
    kAXUIElementDestroyedNotification, kAXWindowCreatedNotification,
    kAXWindowDeminiaturizedNotification, kAXWindowMiniaturizedNotification,
    kAXWindowMovedNotification, kAXWindowResizedNotification,
};
use block2::RcBlock;
use core_foundation::base::TCFType;
use core_foundation::runloop::{CFRunLoop, CFRunLoopSource};
use core_foundation::string::CFString;
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use core_foundation_sys::runloop::kCFRunLoopDefaultMode;
use core_foundation_sys::string::CFStringRef;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSNotification, NSString as ObjcNSString};

use crate::ax;
use crate::quit_on_close;
use crate::snap;

// Every 1-3s per the handover; this is the *authoritative* rebuild, not an optimisation —
// AXObserver notifications are lossy hints that a refresh is due, never applied as deltas.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub window_id: u32,
    pub pid: i32,
    pub bundle_id: String,
    pub title: String,
    pub minimized: bool,
}

// The serial queue AX work runs on, and the callback to run on the main thread after each
// poll cycle publishes a fresh model.
type Scheduler = (DispatchRetained<DispatchQueue>, fn());

thread_local! {
    // Everything below is main-thread-only state: poll results always arrive via
    // `DispatchQueue::main().exec_async`, and observer setup/callbacks run on the main
    // thread too (see `ensure_observer`) — so plain `RefCell`s are enough, no locking.
    static CURRENT: RefCell<Vec<WindowInfo>> = const { RefCell::new(Vec::new()) };
    static SCHEDULER: RefCell<Option<Scheduler>> = const { RefCell::new(None) };
    static OBSERVERS: RefCell<HashMap<i32, ObserverHandle>> = RefCell::new(HashMap::new());
}

pub fn current() -> Vec<WindowInfo> {
    CURRENT.with(|c| c.borrow().clone())
}

/// One taskbar icon's worth of windows, all belonging to the same running app (`pid`).
/// `windows` keeps whatever order `current()` had them in — already stable across polls
/// thanks to `reconcile`, so grouping doesn't need its own ordering logic on top.
pub struct AppWindows {
    pub pid: i32,
    pub bundle_id: String,
    pub windows: Vec<WindowInfo>,
}

pub fn current_grouped() -> Vec<AppWindows> {
    let mut groups: Vec<AppWindows> = Vec::new();
    for window in current() {
        match groups.iter_mut().find(|g| g.pid == window.pid) {
            Some(group) => group.windows.push(window),
            None => groups.push(AppWindows {
                pid: window.pid,
                bundle_id: window.bundle_id.clone(),
                windows: vec![window],
            }),
        }
    }
    groups
}

/// Starts the reconciliation poll on a dedicated serial queue and keeps it running for the
/// process lifetime, and wires up AXObserver-triggered early refreshes alongside it.
/// `on_update` is called on the main thread after each cycle publishes a fresh model — a
/// plain fn pointer (not a capturing closure) so it trivially satisfies the `Send + 'static`
/// bounds GCD's async dispatch requires, no Rc/Arc gymnastics needed.
pub fn start(on_update: fn()) {
    let ax_queue = DispatchQueue::new("com.starryware.kock.ax", None);
    SCHEDULER.with(|s| *s.borrow_mut() = Some((ax_queue.clone(), on_update)));

    schedule_cycle(ax_queue);

    subscribe_workspace_notifications();
    observe_running_apps();
}

/// Registers an AX observer for every running regular app. Safe to call again: apps that
/// already have one are skipped, and ones whose registration failed are retried — which is
/// what makes it the way to catch up after Accessibility is granted late.
pub fn observe_running_apps() {
    for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        if app.activationPolicy() == NSApplicationActivationPolicy::Regular {
            ensure_observer(app.processIdentifier());
        }
    }
}

/// AXObserver notifications never carry their own re-read of state — they're the "hint that
/// a refresh is due" half of the model. This runs one extra cycle immediately, alongside
/// (not instead of) the regular timer.
pub(crate) fn trigger_refresh_now() {
    SCHEDULER.with(|s| {
        if let Some((ax_queue, _)) = s.borrow().as_ref() {
            run_cycle(ax_queue.clone());
        }
    });
}

/// Click-to-raise. Called from the main thread (a button action always fires there); looks
/// up which pid owns `window_id` from the last-published model, then hops to the AX queue —
/// `ax::raise` is blocking IPC same as everything else in that module.
pub fn raise(window_id: u32) {
    let Some(pid) = CURRENT.with(|c| {
        c.borrow()
            .iter()
            .find(|w| w.window_id == window_id)
            .map(|w| w.pid)
    }) else {
        return;
    };
    SCHEDULER.with(|s| {
        if let Some((ax_queue, _)) = s.borrow().as_ref() {
            ax_queue.exec_async(move || ax::raise(pid, window_id));
        }
    });
}

/// The hover popup's close button. Force quits (SIGKILL) the whole app owning `window_id`,
/// not just that window — it's for apps wedged badly enough that closing them normally
/// doesn't work, so it deliberately skips any "save changes?" handshake.
pub fn force_quit(window_id: u32) {
    let Some(pid) = CURRENT.with(|c| {
        c.borrow()
            .iter()
            .find(|w| w.window_id == window_id)
            .map(|w| w.pid)
    }) else {
        return;
    };
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        app.forceTerminate();
    }
}

/// Click-to-minimize, the other half of `raise` — KDE's "clicking the task you're already in
/// puts it away" behaviour (see `button_target`). Minimizes every one of the app's real
/// windows rather than just its frontmost one, matching what a taskbar icon actually stands
/// for here: one grouped entry for the whole app, not a specific window. Same main-thread ->
/// AX-queue hop as `raise`, for the same reason.
pub fn minimize_app(pid: i32) {
    run_on_ax_queue(move || {
        for window in ax::windows_for_pid(pid) {
            // Same filter the poll applies — no point (and some risk) in minimizing the
            // phantom/desktop windows that never earn a taskbar entry in the first place.
            if is_real_window(window, &ax::subrole(window)) {
                ax::set_minimized(window, true);
            }
            ax::release_window(window);
        }
    });
}

/// Lets other modules (currently just `snap`) piggyback on the same serial AX queue as
/// everything else here, rather than each owning a separate one — AX calls into the same
/// target process from two different queues at once is exactly the kind of thing that's
/// unsafe to reason about, so there's deliberately only ever one.
pub(crate) fn run_on_ax_queue(f: impl FnOnce() + Send + 'static) {
    SCHEDULER.with(|s| {
        if let Some((ax_queue, _)) = s.borrow().as_ref() {
            ax_queue.exec_async(f);
        }
    });
}

fn run_cycle(ax_queue: DispatchRetained<DispatchQueue>) {
    // The AX enumeration below is blocking IPC into every other app on the system — it must
    // never run on the main thread, hence handing it to this dedicated serial queue.
    ax_queue.exec_async(move || {
        let windows = poll_once();
        DispatchQueue::main().exec_async(move || {
            let emptied: Vec<i32> = CURRENT.with(|c| {
                let mut c = c.borrow_mut();
                let had_windows: HashSet<i32> = c.iter().map(|w| w.pid).collect();
                *c = reconcile(&c, windows);
                let has_windows: HashSet<i32> = c.iter().map(|w| w.pid).collect();
                had_windows.difference(&has_windows).copied().collect()
            });
            for pid in emptied {
                quit_on_close::windows_gone(pid);
            }
            SCHEDULER.with(|s| {
                if let Some((_, on_update)) = s.borrow().as_ref() {
                    on_update();
                }
            });
        });
    });
}

// AX's `kAXWindowsAttribute` array isn't documented to return windows in any stable order —
// some apps (Electron ones exposing windows via `AXManualAccessibility` in particular) reorder
// it by recency/focus between polls. Rendering positions buttons by index, so a bare replace
// here reads as icons visually swapping every ~POLL_INTERVAL. Keeping each window's position
// from the previous snapshot as long as it still exists, and only appending genuinely new
// windows at the end, makes the button order stable across polls that don't actually add or
// close anything.
fn reconcile(previous: &[WindowInfo], fresh: Vec<WindowInfo>) -> Vec<WindowInfo> {
    let fresh_by_id: HashMap<u32, &WindowInfo> = fresh.iter().map(|w| (w.window_id, w)).collect();
    let mut seen = HashSet::with_capacity(fresh.len());
    let mut result = Vec::with_capacity(fresh.len());

    for prev in previous {
        if let Some(&w) = fresh_by_id.get(&prev.window_id) {
            result.push(w.clone());
            seen.insert(prev.window_id);
        }
    }
    for w in &fresh {
        if seen.insert(w.window_id) {
            result.push(w.clone());
        }
    }
    result
}

fn schedule_cycle(ax_queue: DispatchRetained<DispatchQueue>) {
    run_cycle(ax_queue.clone());
    let _ = DispatchQueue::main().after(
        POLL_INTERVAL
            .try_into()
            .expect("POLL_INTERVAL fits in a DispatchTime delta"),
        move || schedule_cycle(ax_queue),
    );
}

struct ObserverHandle {
    observer: AXObserverRef,
    run_loop_source: CFRunLoopSource,
}

const AX_NOTIFICATIONS: [&str; 9] = [
    kAXWindowCreatedNotification,
    kAXUIElementDestroyedNotification,
    kAXTitleChangedNotification,
    kAXWindowMiniaturizedNotification,
    kAXWindowDeminiaturizedNotification,
    kAXFocusedWindowChangedNotification,
    kAXApplicationActivatedNotification,
    kAXWindowMovedNotification,
    kAXWindowResizedNotification,
];

// AXObserverCreate/AddNotification are registration calls (subscribe-and-return), not
// attribute reads that block waiting on the target app's current state — unlike the poll
// above, keeping these on the main thread is a deliberate, bounded exception to "never call
// AX off the AX queue", not an oversight.
fn ensure_observer(pid: i32) {
    if OBSERVERS.with(|o| o.borrow().contains_key(&pid)) {
        return;
    }

    let mut observer: AXObserverRef = std::ptr::null_mut();
    let err = unsafe { AXObserverCreate(pid, ax_observer_callback, &mut observer) };
    if err != kAXErrorSuccess || observer.is_null() {
        return;
    }

    let app_element = unsafe { AXUIElementCreateApplication(pid) };
    if app_element.is_null() {
        unsafe { CFRelease(observer as CFTypeRef) };
        return;
    }

    for notification in AX_NOTIFICATIONS {
        let name = CFString::new(notification);
        unsafe {
            AXObserverAddNotification(
                observer,
                app_element,
                name.as_concrete_TypeRef(),
                std::ptr::null_mut(),
            )
        };
    }
    unsafe { CFRelease(app_element as CFTypeRef) };

    let raw_source = unsafe { AXObserverGetRunLoopSource(observer) };
    let run_loop_source = unsafe { CFRunLoopSource::wrap_under_get_rule(raw_source) };
    CFRunLoop::get_current().add_source(&run_loop_source, unsafe { kCFRunLoopDefaultMode });

    OBSERVERS.with(|o| {
        o.borrow_mut().insert(
            pid,
            ObserverHandle {
                observer,
                run_loop_source,
            },
        )
    });
}

fn teardown_observer(pid: i32) {
    let Some(handle) = OBSERVERS.with(|o| o.borrow_mut().remove(&pid)) else {
        return;
    };
    CFRunLoop::get_current()
        .remove_source(&handle.run_loop_source, unsafe { kCFRunLoopDefaultMode });
    unsafe { CFRelease(handle.observer as CFTypeRef) };
}

// Every notification still means "something changed, re-poll soon" — the reconciliation poll
// is what re-derives the window *list*. Move/resize/created are the exceptions: correcting a
// window that now overlaps the bar (see `snap`) needs to happen right when it's dragged or
// tiled there, not on the next up-to-2s poll tick, so those cases get handled immediately
// instead of waiting on the regular refresh. Created matters just as much as move/resize: an
// app relaunching (e.g. Slack) can hand back a window already sized to fill the whole screen
// from its last session, and that's never followed by a move/resize of its own.
unsafe extern "C" fn ax_observer_callback(
    _observer: AXObserverRef,
    element: AXUIElementRef,
    notification: CFStringRef,
    _refcon: *mut c_void,
) {
    let name = unsafe { CFString::wrap_under_get_rule(notification) }.to_string();
    if name == kAXWindowMovedNotification
        || name == kAXWindowResizedNotification
        || name == kAXWindowCreatedNotification
    {
        // `element` is only guaranteed valid for this callback's duration; `snap::maybe_correct`
        // retains it before this returns since the actual correction runs asynchronously on
        // the AX queue.
        snap::maybe_correct(element);
    }
    if name == kAXWindowDeminiaturizedNotification || name == kAXWindowCreatedNotification {
        crate::show_desktop::clear();
    }
    trigger_refresh_now();
}

fn subscribe_workspace_notifications() {
    let center = NSWorkspace::sharedWorkspace().notificationCenter();

    let launch_block = RcBlock::new(move |note: NonNull<NSNotification>| {
        let note = unsafe { note.as_ref() };
        if let Some(app) = notification_app(note) {
            if app.activationPolicy() == NSApplicationActivationPolicy::Regular {
                ensure_observer(app.processIdentifier());
                trigger_refresh_now();
            }
        }
    });
    let _ = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(objc2_app_kit::NSWorkspaceDidLaunchApplicationNotification),
            None,
            None,
            &launch_block,
        )
    };
    std::mem::forget(launch_block);

    let terminate_block = RcBlock::new(move |note: NonNull<NSNotification>| {
        let note = unsafe { note.as_ref() };
        if let Some(app) = notification_app(note) {
            teardown_observer(app.processIdentifier());
            trigger_refresh_now();
        }
    });
    let _ = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(objc2_app_kit::NSWorkspaceDidTerminateApplicationNotification),
            None,
            None,
            &terminate_block,
        )
    };
    // Leaking the block/observer tokens is fine here: kock runs for the process
    // lifetime and never tears these down.
    std::mem::forget(terminate_block);
}

fn notification_app(note: &NSNotification) -> Option<objc2::rc::Retained<NSRunningApplication>> {
    let user_info = note.userInfo()?;
    let key: &ObjcNSString = unsafe { objc2_app_kit::NSWorkspaceApplicationKey };
    let obj = user_info.objectForKey(key)?;
    obj.downcast::<NSRunningApplication>().ok()
}

/// Runs synchronously on whatever thread calls it — callers are responsible for keeping this
/// off the main thread. Rebuilds the whole window list from scratch every time; see the
/// module doc comment on `start` for why deltas from observers are never applied directly.
fn poll_once() -> Vec<WindowInfo> {
    let mut windows = Vec::new();
    let mut front_fullscreen = false;

    // NSRunningApplication's properties are documented as thread-safe/atomic reads (they
    // just lag the main run loop by one turn), so this is fine to call from here — unlike
    // the AX calls below, it's not blocking IPC into another process.
    for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        let pid = app.processIdentifier();
        // The pin list persists across relaunches by bundle id, not pid — a pid is only ever
        // valid for the process's current lifetime.
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();

        for window in ax::windows_for_pid(pid) {
            // Self-heals any window the notification-driven `snap::maybe_correct`/
            // `snap::recheck_all` paths missed (e.g. a dropped AX notification, or a window
            // already mistiled before kock last started) — this poll already touches
            // every window every `POLL_INTERVAL`, so piggybacking the correction here means
            // nothing can stay stuck under the bar for longer than one poll tick.
            snap::correct(window);
            if app.isActive() && ax::fullscreen(window) {
                front_fullscreen = true;
            }
            if let Some(window_id) = ax::window_id(window) {
                let subrole = ax::subrole(window);
                if is_real_window(window, &subrole) {
                    windows.push(WindowInfo {
                        window_id,
                        pid,
                        bundle_id: bundle_id.clone(),
                        title: ax::title(window).unwrap_or_default(),
                        minimized: ax::minimized(window),
                    });
                }
            }
            ax::release_window(window);
        }
    }

    snap::set_front_fullscreen(front_fullscreen);
    windows
}

// Smallest an `AXUnknown` window can be and still count as real — see `is_real_window`.
const MIN_UNKNOWN_WINDOW_SIZE: f64 = 100.0;

// Learned from watching real apps' AX windows, not guessed: a missing subrole (Finder's desktop
// window) and `AXUnknown` (kitty's phantom empty-title window alongside its real one) both
// show up as clutter that isn't a real, raisable user window. But `AXUnknown` alone isn't
// enough to reject on: apps that draw their own title bar (frameless Qt windows, e.g.
// DSView) report their *main* window as `AXUnknown` with an empty title too, since there's
// no standard window chrome for AX to describe. Size is what tells the two apart — a real
// frameless main window is full-sized, the phantom isn't.
pub(crate) fn is_real_window(window_element: AXUIElementRef, subrole: &Option<String>) -> bool {
    match subrole.as_deref() {
        None => false,
        Some("AXUnknown") => ax::frame(window_element).is_some_and(|(_, size)| {
            size.width >= MIN_UNKNOWN_WINDOW_SIZE && size.height >= MIN_UNKNOWN_WINDOW_SIZE
        }),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u32, title: &str) -> WindowInfo {
        WindowInfo {
            window_id: id,
            pid: 1,
            bundle_id: "com.example.app".to_string(),
            title: title.to_string(),
            minimized: false,
        }
    }

    fn ids(windows: &[WindowInfo]) -> Vec<u32> {
        windows.iter().map(|w| w.window_id).collect()
    }

    #[test]
    fn reordered_poll_keeps_the_previous_order() {
        let previous = vec![window(1, "a"), window(2, "b"), window(3, "c")];
        let fresh = vec![window(3, "c"), window(1, "a"), window(2, "b")];
        assert_eq!(ids(&reconcile(&previous, fresh)), [1, 2, 3]);
    }

    #[test]
    fn new_windows_are_appended_in_poll_order() {
        let previous = vec![window(1, "a")];
        let fresh = vec![window(9, "z"), window(1, "a"), window(5, "y")];
        assert_eq!(ids(&reconcile(&previous, fresh)), [1, 9, 5]);
    }

    #[test]
    fn closed_windows_drop_out_without_moving_the_rest() {
        let previous = vec![window(1, "a"), window(2, "b"), window(3, "c")];
        let fresh = vec![window(3, "c"), window(1, "a")];
        assert_eq!(ids(&reconcile(&previous, fresh)), [1, 3]);
    }

    #[test]
    fn fresh_data_replaces_stale_data_but_not_position() {
        let previous = vec![window(1, "old title"), window(2, "b")];
        let fresh = vec![window(2, "b"), window(1, "new title")];
        let result = reconcile(&previous, fresh);
        assert_eq!(ids(&result), [1, 2]);
        assert_eq!(result[0].title, "new title");
    }

    #[test]
    fn first_poll_uses_the_fresh_order() {
        let fresh = vec![window(4, "d"), window(2, "b")];
        assert_eq!(ids(&reconcile(&[], fresh)), [4, 2]);
    }
}
