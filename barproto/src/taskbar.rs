use std::collections::HashSet;

use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSImage, NSRunningApplication, NSWorkspace,
    NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{NSString, NSURL};

use crate::model::{self, WindowInfo};
use crate::pins;

/// One taskbar icon. Either a pinned app that isn't currently running (`pid: None`, no
/// windows) or a running app (pinned or not) with its windows attached — see `slots` for how
/// the two get merged into a single ordered list.
pub struct Slot {
    pub bundle_id: String,
    pub app_name: String,
    pub pid: Option<i32>,
    pub windows: Vec<WindowInfo>,
    pub pinned: bool,
}

/// Pinned apps first, in the exact order they were pinned (per Matt's "no matter what" —
/// this never reorders itself based on launch order, focus, or anything else), followed by
/// whatever's running but not pinned, in `current_grouped`'s existing stable order.
pub fn slots() -> Vec<Slot> {
    let groups = model::current_grouped();
    let pinned_ids = pins::pinned();
    let mut used = HashSet::with_capacity(pinned_ids.len());
    let mut result = Vec::with_capacity(groups.len().max(pinned_ids.len()));

    for bundle_id in &pinned_ids {
        used.insert(bundle_id.clone());
        match groups.iter().find(|g| &g.bundle_id == bundle_id) {
            Some(group) => result.push(Slot {
                bundle_id: bundle_id.clone(),
                app_name: group.app_name.clone(),
                pid: Some(group.pid),
                windows: group.windows.clone(),
                pinned: true,
            }),
            None => result.push(Slot {
                bundle_id: bundle_id.clone(),
                app_name: display_name(bundle_id),
                pid: None,
                windows: Vec::new(),
                pinned: true,
            }),
        }
    }

    for group in groups {
        if !used.contains(&group.bundle_id) {
            result.push(Slot {
                bundle_id: group.bundle_id.clone(),
                app_name: group.app_name.clone(),
                pid: Some(group.pid),
                windows: group.windows,
                pinned: false,
            });
        }
    }

    result
}

/// Whether this slot's app is the one the user is currently working in — frontmost, *and*
/// with at least one window actually on screen. That second half matters: an app can stay
/// frontmost with every window minimized (Spotify right after minimizing its only window), and
/// in that state there's nothing on screen for the icon's highlight to correspond to, nor
/// anything left for a click to minimize.
///
/// Deliberately re-read from `NSWorkspace` on each call rather than tracked in `model`: the
/// frontmost app changes for reasons that have nothing to do with windows opening or closing
/// (Cmd-Tab, clicking straight into another app), so there's no model event to hang it off,
/// and this is a cheap non-blocking property read rather than AX IPC.
pub fn is_active(slot: &Slot) -> bool {
    if !slot.windows.iter().any(|w| !w.minimized) {
        return false;
    }
    let frontmost = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .and_then(|app| app.bundleIdentifier())
        .map(|id| id.to_string());
    frontmost.as_deref() == Some(slot.bundle_id.as_str())
}

pub fn app_url(bundle_id: &str) -> Option<Retained<NSURL>> {
    NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))
}

// SHOW_TITLES is off by default, so this only ever surfaces via the (rare) not-running pinned
// icon's tooltip/title — good enough to just derive it from the app bundle's filename rather
// than reading its Info.plist for a display name.
fn display_name(bundle_id: &str) -> String {
    app_url(bundle_id)
        .and_then(|url| url.lastPathComponent())
        .map(|name| name.to_string())
        .map(|name| name.trim_end_matches(".app").to_string())
        .unwrap_or_else(|| bundle_id.to_string())
}

pub fn icon_for(slot: &Slot) -> Option<Retained<NSImage>> {
    match slot.pid {
        Some(pid) => {
            NSRunningApplication::runningApplicationWithProcessIdentifier(pid).and_then(|a| a.icon())
        }
        None => {
            let path = app_url(&slot.bundle_id)?.path()?;
            Some(NSWorkspace::sharedWorkspace().iconForFile(&path))
        }
    }
}

/// Used when an icon is clicked with no windows open — either a pinned app that isn't running
/// yet, or one that is running but currently has zero windows, whether because it keeps running
/// with its window closed (Spotify et al) or because the window itself was actually closed via
/// its own close button (Slack et al) rather than the app quitting.
///
/// Both need `openApplicationAtURL` — against an already-running process, that's what sends
/// the "reopen" Apple Event a real Dock-icon click would, which is the only thing that actually
/// recreates/unhides the main window if there isn't one; plain activation has nothing to bring
/// forward otherwise. But that event's own activation isn't reliable on its own either (Spotify
/// has been seen unhiding its window without raising it above whatever was already in front),
/// so activating the running instance directly, every time, is what actually guarantees it ends
/// up frontmost.
pub fn launch(bundle_id: &str) {
    let Some(url) = app_url(bundle_id) else {
        return;
    };
    let config = NSWorkspaceOpenConfiguration::configuration();
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
        &url,
        &config,
        None,
    );

    let running =
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id));
    for app in running.iter() {
        app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
    }
}
