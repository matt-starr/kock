use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSImage, NSRunningApplication, NSWorkspace,
    NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{NSBundle, NSString, NSURL};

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

thread_local! {
    // `bundle_icon` reads an .icns off disk, unlike the system icon lookups it sits in front
    // of, which are already cached in-process — and `icon_for` runs for every slot on every
    // render (~every 2s), on the main thread. Memoized per bundle id rather than repeated.
    // An app's icon changing mid-session (an update landing while barproto is up) is rare
    // enough not to be worth invalidating for; a restart picks it up.
    static BUNDLE_ICON_CACHE: RefCell<HashMap<String, Option<Retained<NSImage>>>> =
        RefCell::new(HashMap::new());
}

/// The app's own icon artwork, read straight out of its bundle rather than asked for from
/// `NSWorkspace`/`NSRunningApplication`.
///
/// Why bypass those: for a bundle that declares only a legacy `CFBundleIconFile` (an `.icns`)
/// and has no asset-catalog icon, the system doesn't hand that artwork back as-is — it insets
/// it and composites it onto a light rounded backing plate. Sitting next to apps that *do*
/// ship an asset-catalog icon (`CFBundleIconName` + `Assets.car`), which come back untouched,
/// that plate reads as a white border around the icon. Obsidian and Slack are both Electron
/// apps shipping a legacy `.icns` only, which is exactly why they were the two that showed it;
/// their `.icns` files themselves have no such border at any representation.
///
/// Deliberately scoped to only that legacy case: a bundle declaring `CFBundleIconName` gets
/// `None` here and falls through to the system icon, which is authoritative for it. Reading
/// such an app's `.icns` instead would risk drawing a stale icon it no longer uses (Firefox
/// and Spotify both still carry one alongside their current asset-catalog icon).
fn bundle_icon(bundle_id: &str) -> Option<Retained<NSImage>> {
    let url = app_url(bundle_id)?;
    let bundle = NSBundle::bundleWithURL(&url)?;
    if bundle
        .objectForInfoDictionaryKey(&NSString::from_str("CFBundleIconName"))
        .is_some()
    {
        return None;
    }

    let name = bundle.objectForInfoDictionaryKey(&NSString::from_str("CFBundleIconFile"))?;
    let name = name.downcast_ref::<NSString>()?.to_string();
    // CFBundleIconFile is documented as carrying the `.icns` extension optionally, so it has
    // to be stripped before being handed back as the extension argument below.
    let stem = name.strip_suffix(".icns").unwrap_or(&name);
    let url = bundle.URLForResource_withExtension(
        Some(&NSString::from_str(stem)),
        Some(&NSString::from_str("icns")),
    )?;
    let image = NSImage::initWithContentsOfURL(NSImage::alloc(), &url)?;
    drop_small_representations(&image);
    Some(image)
}

// The smallest icon size that reliably carries the standard macOS icon-grid padding — the
// ~9% transparent margin that keeps an app icon from touching the edges of its square.
const MIN_ICON_REPRESENTATION: isize = 128;

/// Throws away an icns's 16px/32px representations so the bar always scales a large one down.
///
/// Those small representations are a legacy convention: they're hand-tuned for a size where
/// the padding would cost too many pixels to be worth keeping, so they're drawn full-bleed
/// instead. Obsidian's and Slack's are (0% and ~3% padding respectively, against ~9% at every
/// size from 128px up). The bar draws icons around 40px, close enough to 32 that AppKit picks
/// one of those full-bleed variants — which is why, with the backing plate gone, those two
/// icons rendered visibly larger than their neighbours, edge to edge in the button while
/// everything else sat inset.
///
/// Nothing here special-cases those two apps: any icon whose large representations are already
/// consistently padded is unaffected, since dropping a small variant only changes which
/// representation gets scaled, never the artwork.
fn drop_small_representations(image: &NSImage) {
    let representations = image.representations();
    // The largest available representation is the floor — an icns with nothing at 128px or
    // above must keep whatever it has rather than be stripped down to no representations at
    // all, which would leave a blank icon.
    let largest = representations
        .iter()
        .map(|rep| rep.pixelsWide())
        .max()
        .unwrap_or(0);
    let threshold = MIN_ICON_REPRESENTATION.min(largest);

    // Collected before removing any: `representations` isn't documented as handing back a
    // detached copy, so removing mid-iteration risks mutating the very array being walked.
    let doomed: Vec<_> = representations
        .iter()
        .filter(|rep| rep.pixelsWide() < threshold)
        .collect();
    for rep in doomed {
        image.removeRepresentation(&rep);
    }
}

fn cached_bundle_icon(bundle_id: &str) -> Option<Retained<NSImage>> {
    // `.cloned()` on the lookup, not `.flatten()`: a cached `None` ("this app has no legacy
    // icon to read") is a real answer to keep, not a cache miss to retry every render.
    if let Some(cached) = BUNDLE_ICON_CACHE.with(|c| c.borrow().get(bundle_id).cloned()) {
        return cached;
    }
    let icon = bundle_icon(bundle_id);
    BUNDLE_ICON_CACHE.with(|c| {
        c.borrow_mut().insert(bundle_id.to_string(), icon.clone());
    });
    icon
}

pub fn icon_for(slot: &Slot) -> Option<Retained<NSImage>> {
    icon_for_app(&slot.bundle_id, slot.pid)
}

/// Same icon the taskbar would draw, for a bundle id alone — the Applications menu's grid has
/// no `Slot` to hand over, but must not end up drawing a differently-sourced icon for the same
/// app.
pub fn icon_for_bundle_id(bundle_id: &str) -> Option<Retained<NSImage>> {
    icon_for_app(bundle_id, None)
}

fn icon_for_app(bundle_id: &str, pid: Option<i32>) -> Option<Retained<NSImage>> {
    if let Some(icon) = cached_bundle_icon(bundle_id) {
        return Some(icon);
    }
    // Only reached for apps with a modern asset-catalog icon, which the system renders
    // faithfully. A running one is asked directly, since an app can swap its own Dock icon at
    // runtime and that live version is the truer answer.
    match pid {
        Some(pid) => {
            NSRunningApplication::runningApplicationWithProcessIdentifier(pid).and_then(|a| a.icon())
        }
        None => {
            let path = app_url(bundle_id)?.path()?;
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
