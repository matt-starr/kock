use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2::AnyThread;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSBitmapImageRep, NSCompositingOperation, NSGraphicsContext,
    NSImage, NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration,
    NSDeviceRGBColorSpace,
};
use objc2_foundation::{NSBundle, NSPoint, NSRect, NSSize, NSString, NSURL};

use crate::model::{self, WindowInfo};
use crate::pins;

/// One taskbar icon. Either a pinned app that isn't currently running (`pid: None`, no
/// windows) or a running app (pinned or not) with its windows attached — see `slots` for how
/// the two get merged into a single ordered list.
pub struct Slot {
    /// This icon's identity, unique across the whole bar — unlike `bundle_id`, which isn't:
    /// the same app can be running twice (two Firefox profiles, say), and each instance earns
    /// its own icon. Carried on the button's `identifier`, and what every click/hover path
    /// resolves back through (`slot_for_key`) to reach this exact slot rather than whichever
    /// sibling happened to come first.
    pub key: String,
    pub bundle_id: String,
    pub app_name: String,
    pub pid: Option<i32>,
    pub windows: Vec<WindowInfo>,
    pub pinned: bool,
}

/// A pid is what actually distinguishes two instances of one app, so it's what makes the key
/// unique. A pinned app that isn't running has no pid and can only ever have the one icon, so
/// its bare bundle id is already unique — and staying stable across that app's relaunches is
/// worth more there than a uniformly-shaped key.
fn slot_key(bundle_id: &str, pid: Option<i32>) -> String {
    match pid {
        Some(pid) => format!("{bundle_id}#{pid}"),
        None => bundle_id.to_string(),
    }
}

/// Pinned apps first, in the exact order they were pinned (per Matt's "no matter what" —
/// this never reorders itself based on launch order, focus, or anything else), followed by
/// whatever's running without a pin of its own to sit under, in `current_grouped`'s existing
/// stable order.
///
/// Claiming is tracked per *pid*, not per bundle id: a pin is one icon's worth of reservation,
/// so a second instance of an already-pinned app isn't swallowed by it — it falls through to
/// the second pass and gets its own icon, exactly like an unpinned app would.
pub fn slots() -> Vec<Slot> {
    let groups = model::current_grouped();
    let pinned_ids = pins::pinned();
    let mut claimed: HashSet<i32> = HashSet::with_capacity(pinned_ids.len());
    let mut result = Vec::with_capacity(groups.len().max(pinned_ids.len()));

    for bundle_id in &pinned_ids {
        // Lowest pid, rather than the first matching group, so which of two instances sits in
        // the pinned position is decided by launch order and nothing else. Group order tracks
        // window order, which shuffles when an instance closes and reopens its last window —
        // enough to make the two icons swap places, and with them their Option+N positions.
        let group = groups
            .iter()
            .filter(|g| &g.bundle_id == bundle_id && !claimed.contains(&g.pid))
            .min_by_key(|g| g.pid);
        match group {
            Some(group) => {
                claimed.insert(group.pid);
                result.push(Slot {
                    key: slot_key(bundle_id, Some(group.pid)),
                    bundle_id: bundle_id.clone(),
                    app_name: group.app_name.clone(),
                    pid: Some(group.pid),
                    windows: group.windows.clone(),
                    pinned: true,
                });
            }
            None => result.push(Slot {
                key: slot_key(bundle_id, None),
                bundle_id: bundle_id.clone(),
                app_name: display_name(bundle_id),
                pid: None,
                windows: Vec::new(),
                pinned: true,
            }),
        }
    }

    for group in groups {
        if !claimed.contains(&group.pid) {
            result.push(Slot {
                key: slot_key(&group.bundle_id, Some(group.pid)),
                // Read from the pin list rather than hardcoded false: this pass now also
                // carries the *extra* instances of pinned apps, and `pinned` is what labels
                // the right-click item Pin vs Unpin. Calling those unpinned would print "Pin"
                // on an icon whose app is already pinned, where a click would unpin it.
                pinned: pins::is_pinned(&group.bundle_id),
                bundle_id: group.bundle_id,
                app_name: group.app_name,
                windows: group.windows,
                pid: Some(group.pid),
            });
        }
    }

    result
}

/// Resolves a button's `identifier` back to the slot it was rendered from. Returns `None` if
/// that icon is gone from the current model — a click landing after the app quit, say.
pub fn slot_for_key(key: &str) -> Option<Slot> {
    slots().into_iter().find(|s| s.key == key)
}

/// For callers that only ever have a bundle id to go on — currently just the Applications
/// menu's grid, whose cells stand for installed apps, not for specific running instances. With
/// an app running twice this picks whichever instance sits leftmost on the bar; the grid is a
/// launcher, so "bring this app forward" is the whole of what it promises.
pub fn slot_for_bundle_id(bundle_id: &str) -> Option<Slot> {
    slots().into_iter().find(|s| s.bundle_id == bundle_id)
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
///
/// Compared by pid, not bundle id: with the same app running twice, only one of its two icons
/// is the instance the user is actually in, and a bundle-id test would shade both — and, since
/// this same test decides raise-vs-minimize, would also have a click on the idle one minimize
/// it instead of raising it.
pub fn is_active(slot: &Slot) -> bool {
    if !slot.windows.iter().any(|w| !w.minimized) {
        return false;
    }
    // An on-screen window implies a running instance, so this is only guarding an unwrap.
    let Some(pid) = slot.pid else {
        return false;
    };
    let frontmost = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|app| app.processIdentifier());
    frontmost == Some(pid)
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
    // The rasterize-and-measure pass behind `normalized_icon` is far too expensive to repeat
    // for every slot on every render, so its result is memoized the same way — and this cache
    // sits in front of the system-icon path too, which the one above doesn't cover. That does
    // mean an app swapping its own Dock icon at runtime won't be picked up until a restart;
    // the same trade the bundle cache already makes.
    static NORMALIZED_ICON_CACHE: RefCell<HashMap<String, Retained<NSImage>>> =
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

// How much of its square canvas a grid-conforming macOS app icon's artwork actually fills.
// Apple's icon grid leaves roughly a tenth of each side transparent, and the icons that follow
// it cluster tightly: Firefox, Slack and Obsidian all measure 83%, kitty 86%, Finder 88%.
// Icons that ignore the grid and run edge to edge (Wireshark's is a full-bleed 100%) therefore
// draw about a fifth larger than everything sitting beside them in an identical button frame.
const ICON_CONTENT_FILL: f64 = 0.82;
// Side of the square the measurement is rasterized into. Only needs to be big enough for the
// content box to land within a percent or so of its true size, not to look like anything.
const ICON_MEASURE_PIXELS: usize = 64;
// Canvas of the rebuilt icon, in points — comfortably above the ~40pt the bar draws at, so the
// downscale AppKit still does at draw time has pixels to work with on a Retina display.
const NORMALIZED_ICON_SIZE: f64 = 128.0;

/// Measures where an icon's actual artwork sits inside its canvas, by rasterizing it and
/// finding the bounding box of everything that isn't fully transparent. Returns the box's
/// longest side as a fraction of the canvas, plus its center — in AppKit's bottom-left origin
/// coordinates, normalized to 0..1, so `normalized_icon` can place it without a second flip.
///
/// Rasterizing into a bitmap we describe ourselves (rather than asking the image for a
/// representation) is what makes the pixel layout knowable: 8 bits/sample, 4 samples/pixel,
/// non-planar, so alpha is reliably the last byte of each pixel.
fn content_box(image: &NSImage) -> Option<(f64, f64, f64)> {
    let side = ICON_MEASURE_PIXELS as isize;
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            side,
            side,
            8,
            4,
            true,
            false,
            unsafe { NSDeviceRGBColorSpace },
            0,
            0,
        )
    }?;

    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    image.drawInRect_fromRect_operation_fraction(
        NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(ICON_MEASURE_PIXELS as f64, ICON_MEASURE_PIXELS as f64),
        ),
        NSRect::ZERO,
        NSCompositingOperation::Copy,
        1.0,
    );
    NSGraphicsContext::restoreGraphicsState_class();

    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    let bytes_per_row = rep.bytesPerRow() as usize;
    let samples_per_pixel = rep.samplesPerPixel() as usize;
    if samples_per_pixel == 0 {
        return None;
    }

    let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0usize, 0usize);
    for y in 0..ICON_MEASURE_PIXELS {
        for x in 0..ICON_MEASURE_PIXELS {
            // SAFETY: `rep` owns a buffer of `bytes_per_row * height` bytes (it allocated its
            // own, since `planes` was null), and this indexes strictly inside it. Alpha is the
            // last sample of the pixel, per the non-planar RGBA layout requested above.
            let alpha = unsafe {
                *data.add(y * bytes_per_row + x * samples_per_pixel + (samples_per_pixel - 1))
            };
            if alpha > 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x == usize::MAX {
        return None;
    }

    let canvas = ICON_MEASURE_PIXELS as f64;
    let fill = ((max_x - min_x + 1).max(max_y - min_y + 1)) as f64 / canvas;
    let center_x = (min_x + max_x + 1) as f64 / 2.0 / canvas;
    // Bitmap rows run top-down while AppKit draws bottom-up, so this is the one axis that
    // needs flipping — done here rather than at the draw site so callers only ever see
    // AppKit's own convention.
    let center_y = 1.0 - (min_y + max_y + 1) as f64 / 2.0 / canvas;
    Some((fill, center_x, center_y))
}

/// Redraws an over-large icon into a canvas with the standard grid's transparent margin around
/// it, so every icon on the bar presents artwork of the same size regardless of whether its
/// author left room for that margin themselves.
///
/// Only ever shrinks. An icon whose artwork already sits *inside* the grid is left exactly as
/// it is: under-filling is a deliberate choice for some icons (a narrow wordmark, a document
/// glyph), and scaling those up to hit a quota would blow them up past what their author drew,
/// which is a worse failure than the one this fixes.
fn normalized_icon(image: Retained<NSImage>) -> Retained<NSImage> {
    let Some((fill, center_x, center_y)) = content_box(&image) else {
        return image;
    };
    if fill <= ICON_CONTENT_FILL {
        return image;
    }

    let scale = ICON_CONTENT_FILL / fill;
    let drawn = NORMALIZED_ICON_SIZE * scale;
    // Positioned so the *content* box lands centered, not the canvas — an icon drawn
    // off-center inside its own square keeps that offset rather than gaining a second one.
    let origin = NSPoint::new(
        NORMALIZED_ICON_SIZE / 2.0 - center_x * drawn,
        NORMALIZED_ICON_SIZE / 2.0 - center_y * drawn,
    );
    let handler = RcBlock::new(move |_: NSRect| -> Bool {
        image.drawInRect_fromRect_operation_fraction(
            NSRect::new(origin, NSSize::new(drawn, drawn)),
            NSRect::ZERO,
            NSCompositingOperation::SourceOver,
            1.0,
        );
        Bool::YES
    });
    NSImage::imageWithSize_flipped_drawingHandler(
        NSSize::new(NORMALIZED_ICON_SIZE, NORMALIZED_ICON_SIZE),
        false,
        &handler,
    )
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
    if let Some(cached) = NORMALIZED_ICON_CACHE.with(|c| c.borrow().get(bundle_id).cloned()) {
        return Some(cached);
    }
    let icon = normalized_icon(raw_icon_for_app(bundle_id, pid)?);
    // Only successes are cached, unlike `cached_bundle_icon`'s deliberate `None`s: a miss here
    // isn't an answer about the app, it's a lookup that didn't work this time (a pid that just
    // went away, say), and one of those shouldn't leave the icon permanently blank.
    NORMALIZED_ICON_CACHE.with(|c| {
        c.borrow_mut().insert(bundle_id.to_string(), icon.clone());
    });
    Some(icon)
}

fn raw_icon_for_app(bundle_id: &str, pid: Option<i32>) -> Option<Retained<NSImage>> {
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
///
/// `pid` names the one instance being clicked, where the caller knows it (a taskbar icon always
/// does; the Applications grid never does, and passes `None`). It only narrows the activation
/// half: `NSWorkspace` offers no way to aim the reopen event at a specific process, so a
/// zero-window instance of an app running twice may still have its window recreated by whichever
/// of the two the system hands the event to. Narrowing activation is what stops the click
/// raising the sibling instance the user didn't click, which is the visible half of the problem.
pub fn launch(bundle_id: &str, pid: Option<i32>) {
    let Some(url) = app_url(bundle_id) else {
        return;
    };
    let config = NSWorkspaceOpenConfiguration::configuration();
    NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
        &url,
        &config,
        None,
    );

    match pid {
        Some(pid) => {
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
                app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
            }
        }
        // No specific instance in mind — either the app isn't running at all (nothing to
        // activate, and this loop is empty), or the caller genuinely means "the app", so every
        // instance is a fair target.
        None => {
            let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(
                &NSString::from_str(bundle_id),
            );
            for app in running.iter() {
                app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
            }
        }
    }
}
