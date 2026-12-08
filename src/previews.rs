use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::NSImage;
use objc2_core_foundation::Type;
use objc2_core_graphics::{CGImage, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::{NSError, NSSize};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
};

// Captured at twice the size they're drawn, so they stay sharp on a Retina display.
const BACKING_SCALE: f64 = 2.0;

thread_local! {
    // The last thumbnail taken of each window, so reopening a popup shows something real
    // straight away while the fresh capture is in flight. It's also the only picture a
    // minimized window ever gets: ScreenCaptureKit has nothing to capture for one, so it keeps
    // showing however it looked before it went away.
    static CACHE: RefCell<HashMap<u32, Retained<NSImage>>> = RefCell::new(HashMap::new());
}

// The system prompt only ever appears once per app anyway, but asking on every hover would
// still mean a pointless TCC round trip each time.
static ASKED: AtomicBool = AtomicBool::new(false);

pub fn cached(window_id: u32) -> Option<Retained<NSImage>> {
    CACHE.with(|c| c.borrow().get(&window_id).cloned())
}

/// Drops thumbnails of windows that no longer exist. Called after every poll, so the cache
/// can't grow without bound as windows come and go.
pub fn retain_only(window_ids: &[u32]) {
    CACHE.with(|c| c.borrow_mut().retain(|id, _| window_ids.contains(id)));
}

/// Captures each of `window_ids`, scaled to fit within `max_size` points, and hands every
/// result to `deliver` on the main thread as it arrives — in no particular order, and with
/// nothing at all for a window that couldn't be captured (minimized, or already closed).
///
/// Needs Screen Recording permission. Without it this asks once and otherwise does nothing, so
/// the popup just keeps its app-icon placeholders. Note the grant only takes effect once kock
/// restarts: `CGPreflightScreenCaptureAccess` keeps reporting the answer it saw at launch.
pub fn capture(window_ids: Vec<u32>, max_size: NSSize, deliver: fn(u32, Retained<NSImage>)) {
    if !CGPreflightScreenCaptureAccess() {
        if !ASKED.swap(true, Ordering::Relaxed) {
            CGRequestScreenCaptureAccess();
        }
        return;
    }

    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, _error: *mut NSError| {
            let Some(content) = (unsafe { content.as_ref() }) else {
                return;
            };
            for window in unsafe { content.windows() }.iter() {
                if window_ids.contains(&unsafe { window.windowID() }) {
                    capture_window(&window, max_size, deliver);
                }
            }
        },
    );
    // Off-screen windows included: a window on another Space is still worth a fresh picture.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, false, &handler,
        )
    };
}

fn capture_window(window: &SCWindow, max_size: NSSize, deliver: fn(u32, Retained<NSImage>)) {
    let window_id = unsafe { window.windowID() };
    let frame = unsafe { window.frame() };
    if frame.size.width <= 0.0 || frame.size.height <= 0.0 {
        return;
    }
    // Shrink to fit, never enlarge — a tiny window is shown at its real size.
    let scale = (max_size.width / frame.size.width)
        .min(max_size.height / frame.size.height)
        .min(1.0);
    let size = NSSize::new(frame.size.width * scale, frame.size.height * scale);

    let filter = unsafe {
        SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), window)
    };
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth((size.width * BACKING_SCALE).round() as usize);
        config.setHeight((size.height * BACKING_SCALE).round() as usize);
        config.setShowsCursor(false);
        config.setIgnoreShadowsSingleWindow(true);
    }

    let handler = RcBlock::new(move |image: *mut CGImage, _error: *mut NSError| {
        let Some(image) = (unsafe { image.as_ref() }) else {
            return;
        };
        let image = image.retain();
        // `NSImage` and the cache both belong to the main thread; this handler runs on one
        // of ScreenCaptureKit's own queues.
        DispatchQueue::main().exec_async(move || {
            let image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, size);
            CACHE.with(|c| c.borrow_mut().insert(window_id, image.clone()));
            deliver(window_id, image);
        });
    });
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &filter,
            &config,
            Some(&handler),
        )
    };
}
