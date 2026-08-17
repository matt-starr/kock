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
/// yet, or one that is running but currently has zero windows (Spotify et al keep running with
/// their window closed rather than quitting).
///
/// For the latter case, `openApplicationAtURL` alone isn't enough: against an already-running
/// process it just sends the app a "reopen" Apple Event, and it's then up to that app's own
/// reopen handler to actually bring itself frontmost — which isn't reliable (Spotify has been
/// seen unhiding its window without raising it above whatever was already in front). Activating
/// the running instance directly guarantees it, so that's tried first; `openApplicationAtURL`
/// is the fallback for a genuinely fresh launch, which reliably ends up frontmost on its own.
pub fn launch(bundle_id: &str) {
    let running =
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id));
    if running.count() > 0 {
        for app in running.iter() {
            app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
        }
        return;
    }

    let Some(url) = app_url(bundle_id) else {
        return;
    };
    let config = NSWorkspaceOpenConfiguration::configuration();
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
        &url,
        &config,
        None,
    );
}
