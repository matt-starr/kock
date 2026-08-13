use std::ffi::c_void;
use std::ptr::NonNull;

use dispatch2::DispatchQueue;
use objc2_core_foundation::{kCFRunLoopDefaultMode, CFMachPort, CFRunLoop};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventTapProxy, CGEventType,
};

use crate::taskbar;

// Virtual keycodes for the physical "1".."9" row — layout-position-based like Windows' own
// Win+1..9, and unaffected by Option's character remapping (unlike reading the produced
// character, which is exactly the thing Option+1..9 needs suppressed here).
const DIGIT_KEYCODES: [(i64, u32); 9] = [
    (18, 1),
    (19, 2),
    (20, 3),
    (21, 4),
    (23, 5),
    (22, 6),
    (26, 7),
    (28, 8),
    (25, 9),
];

/// Option+1 through Option+9 activate whichever app currently occupies that position in the
/// taskbar (pinned apps first, in pin order, then running-but-unpinned apps) — position-
/// based like Windows' own Win+1..9, not tied to a fixed app, so it stays correct as pins
/// change.
///
/// Uses a `CGEventTap`, not `NSEvent`'s global monitor: the monitor only *observes* events,
/// it can't stop them reaching whatever app is focused, so Option+1..9 would still also type
/// the usual special character (¡, ™, £, ...) into it. An event tap's callback can return
/// null to consume the keystroke instead of passing it through, which is what actually
/// suppresses that. Same permission this project already relies on for the AX side
/// (`AXIsProcessTrusted`) gates event taps too, so this doesn't need a separate grant beyond
/// Accessibility.
pub fn install() {
    let mask: u64 = 1 << CGEventType::KeyDown.0;
    let tap = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            mask,
            Some(tap_callback),
            std::ptr::null_mut(),
        )
    };
    let Some(tap) = tap else {
        return;
    };

    if let Some(source) = CFMachPort::new_run_loop_source(None, Some(&tap), 0) {
        if let Some(run_loop) = CFRunLoop::current() {
            run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
        }
    }
    CGEvent::tap_enable(&tap, true);

    // Leaked deliberately, same as every other long-lived observer/monitor in this codebase:
    // barproto runs for the process lifetime and never removes this tap.
    std::mem::forget(tap);
}

unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    _event_type: CGEventType,
    event: NonNull<CGEvent>,
    _user_info: *mut c_void,
) -> *mut CGEvent {
    let cg_event = unsafe { event.as_ref() };

    if CGEvent::flags(Some(cg_event)).contains(CGEventFlags::MaskAlternate) {
        let keycode = CGEvent::integer_value_field(Some(cg_event), CGEventField::KeyboardEventKeycode);
        if let Some(&(_, digit)) = DIGIT_KEYCODES.iter().find(|&&(kc, _)| kc == keycode) {
            // However this callback ends up being invoked, hop onto the main thread before
            // touching AppKit/taskbar state — same discipline as everywhere else in this
            // codebase.
            DispatchQueue::main().exec_async(move || activate_slot(digit as usize));
            return std::ptr::null_mut();
        }
    }

    event.as_ptr()
}

fn activate_slot(one_based_index: usize) {
    let slots = taskbar::slots();
    let Some(slot) = slots.get(one_based_index - 1) else {
        return;
    };
    match slot.windows.first() {
        Some(window) => crate::model::raise(window.window_id),
        None => taskbar::launch(&slot.bundle_id),
    }
}
