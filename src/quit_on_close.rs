use std::time::Duration;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use dispatch2::DispatchQueue;
use objc2_app_kit::NSRunningApplication;

use crate::{ax, model, settings};

// Apps that must never be quit just for having no windows. Finder is the desktop itself —
// quitting it only makes it relaunch, blanking the desktop icons in between.
const KEEP_RUNNING: &[&str] = &["com.apple.finder"];

// How long an app has to stay windowless before it's quit. Covers apps that briefly have no
// windows mid-transition (a splash screen closing before the main window opens, a window
// moving into its own full-screen Space) so they aren't quit halfway through.
const GRACE: Duration = Duration::from_millis(1500);

const CG_WINDOW_LIST_OPTION_ALL: u32 = 0;
const CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
// kCGSAllSpacesMask: current, other and full-screen Spaces alike.
const CGS_ALL_SPACES_MASK: i32 = 0x7;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    static kCGWindowOwnerPID: CFStringRef;
    static kCGWindowLayer: CFStringRef;
    static kCGWindowNumber: CFStringRef;
    static kCGWindowIsOnscreen: CFStringRef;

    // Private, like `_AXUIElementGetWindow` in `ax`, and likewise needs no SIP changes.
    fn CGSMainConnectionID() -> i32;
    fn CGSCopySpacesForWindows(cid: i32, mask: i32, window_ids: CFArrayRef) -> CFArrayRef;
    fn CGSCopyManagedDisplaySpaces(cid: i32) -> CFArrayRef;
}

/// Windows-style "closing the last window quits the app". macOS keeps an app running with no
/// windows after its red close button, so it lingers in the Dock and a later relaunch just
/// reopens a window in the old process. Called from the main thread whenever an app that had
/// taskbar windows on the last poll has none on this one.
///
/// Losing its taskbar windows isn't proof the user closed them: the AX window list only covers
/// the current Space, so switching Spaces empties it too, and Cmd-H hides windows without
/// closing them. Everything is re-checked after `GRACE` before quitting — see
/// `still_has_windows` and `quit_if_windowless`.
///
/// Does nothing when the "Quit apps when their last window closes" setting is off.
pub fn windows_gone(pid: i32) {
    if !settings::current().quit_on_close {
        return;
    }
    let _ = DispatchQueue::main().after(
        GRACE
            .try_into()
            .expect("GRACE fits in a DispatchTime delta"),
        move || {
            model::run_on_ax_queue(move || {
                if !still_has_windows(pid) {
                    DispatchQueue::main().exec_async(move || quit_if_windowless(pid));
                }
            });
        },
    );
}

fn quit_if_windowless(pid: i32) {
    // Re-checked here as well: the setting can be switched off during the grace period.
    if !settings::current().quit_on_close {
        return;
    }
    let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
        return;
    };
    if app.isTerminated() || app.isHidden() {
        return;
    }
    let bundle_id = app
        .bundleIdentifier()
        .map(|s| s.to_string())
        .unwrap_or_default();
    if KEEP_RUNNING.contains(&bundle_id.as_str()) {
        return;
    }
    // A polite quit, same as Cmd-Q — an app with unsaved work still gets to ask about it.
    app.terminate();
}

/// Blocking AX IPC — run on the AX queue only.
///
/// Two independent checks, and either one finding a window keeps the app alive. AX sees
/// minimized windows but only on the current Space; the window server covers every Space (see
/// `has_window_on_screen_or_elsewhere`). Requiring both to come up empty also means an app
/// that's merely not answering AX — whose window list reads back empty — is never mistaken for
/// one with nothing open.
fn still_has_windows(pid: i32) -> bool {
    let mut has_ax_window = false;
    for window in ax::windows_for_pid(pid) {
        has_ax_window |= model::is_real_window(window, &ax::subrole(window));
        ax::release_window(window);
    }
    has_ax_window || has_window_on_screen_or_elsewhere(pid)
}

/// Whether the window server holds a window of `pid` that's either on screen or sitting on a
/// Space nobody's looking at right now.
///
/// A closed window doesn't necessarily go away: AppKit often keeps it, ordered out but still
/// assigned to the Space it was on, and Slack-style "close to background" apps only ever order
/// theirs out. So belonging to a Space proves nothing. What does: a window on a Space that's
/// currently visible on some display, yet not on screen, has been closed or hidden — while one
/// on a Space that isn't visible could be perfectly alive, and is given the benefit of the doubt.
fn has_window_on_screen_or_elsewhere(pid: i32) -> bool {
    let list = unsafe {
        CGWindowListCopyWindowInfo(
            CG_WINDOW_LIST_OPTION_ALL | CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        )
    };
    // Can't tell either way, so err towards leaving the app running.
    if list.is_null() {
        return true;
    }
    let list: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(list) };
    let (pid_key, layer_key, number_key, onscreen_key) = unsafe {
        (
            CFString::wrap_under_get_rule(kCGWindowOwnerPID),
            CFString::wrap_under_get_rule(kCGWindowLayer),
            CFString::wrap_under_get_rule(kCGWindowNumber),
            CFString::wrap_under_get_rule(kCGWindowIsOnscreen),
        )
    };
    let cid = unsafe { CGSMainConnectionID() };
    let Some(visible) = visible_spaces(cid) else {
        return true;
    };

    list.iter().any(|info| {
        let number = |key: &CFString| {
            info.find(key)
                .and_then(|v| v.downcast::<CFNumber>())
                .and_then(|n| n.to_i64())
        };
        // Layer 0 is ordinary app windows; menus, popovers and the like sit above it.
        if number(&pid_key) != Some(pid as i64) || number(&layer_key) != Some(0) {
            return false;
        }
        let onscreen = info
            .find(&onscreen_key)
            .and_then(|v| v.downcast::<CFBoolean>())
            .is_some_and(bool::from);
        if onscreen {
            return true;
        }
        let Some(window_id) = number(&number_key) else {
            return false;
        };
        spaces_for_window(cid, window_id)
            .is_none_or(|spaces| spaces.iter().any(|space| !visible.contains(space)))
    })
}

/// The Space currently showing on each display, from the private display-spaces snapshot
/// Mission Control itself reads.
fn visible_spaces(cid: i32) -> Option<Vec<i64>> {
    let displays = unsafe { CGSCopyManagedDisplaySpaces(cid) };
    if displays.is_null() {
        return None;
    }
    let displays: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(displays) };
    let current_key = CFString::from_static_string("Current Space");
    let id_key = CFString::from_static_string("ManagedSpaceID");
    Some(
        displays
            .iter()
            .filter_map(|display| {
                let current = display.find(&current_key)?;
                if current.type_of() != CFDictionary::<CFString, CFType>::type_id() {
                    return None;
                }
                let current: CFDictionary<CFString, CFType> = unsafe {
                    CFDictionary::wrap_under_get_rule(current.as_CFTypeRef() as CFDictionaryRef)
                };
                current.find(&id_key)?.downcast::<CFNumber>()?.to_i64()
            })
            .collect(),
    )
}

/// Every Space `window_id` is assigned to; empty for a window that's been fully torn down.
fn spaces_for_window(cid: i32, window_id: i64) -> Option<Vec<i64>> {
    let ids = CFArray::from_CFTypes(&[CFNumber::from(window_id)]);
    let spaces =
        unsafe { CGSCopySpacesForWindows(cid, CGS_ALL_SPACES_MASK, ids.as_concrete_TypeRef()) };
    if spaces.is_null() {
        return None;
    }
    let spaces: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(spaces) };
    Some(
        spaces
            .iter()
            .filter_map(|space| space.downcast::<CFNumber>()?.to_i64())
            .collect(),
    )
}
