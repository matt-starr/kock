use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;

use dispatch2::DispatchQueue;
use objc2::rc::autoreleasepool;
use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, kCFRunLoopDefaultMode};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventTapProxy, CGEventType,
};

// Every modifier a `FlagsChanged` event can report — used to check "is Option the *only*
// modifier currently held", not just "is Option held" (which would also fire for e.g.
// Cmd+Option combos).
const ALL_MODIFIERS: CGEventFlags = CGEventFlags::MaskShift
    .union(CGEventFlags::MaskControl)
    .union(CGEventFlags::MaskAlternate)
    .union(CGEventFlags::MaskCommand)
    .union(CGEventFlags::MaskSecondaryFn);

thread_local! {
    // Tracks a bare Option press-and-release (no other key or modifier in between) across
    // separate `FlagsChanged` callback invocations — set true the moment Option becomes the
    // only modifier held, cleared by any other key/modifier joining in, and consumed (checked
    // then reset) the moment every modifier lets go.
    static OPTION_TAP_CANDIDATE: RefCell<bool> = const { RefCell::new(false) };

    // The tap's own port, kept alive for the lifetime of the tap thread. Held here rather
    // than leaked with `mem::forget` specifically so `tap_callback` can reach back and
    // re-arm the tap after the window server disables it — see the disable branch there.
    // Only ever touched from the tap thread, which is where both `run_tap_loop` and every
    // callback invocation run.
    static TAP: RefCell<Option<CFRetained<CFMachPort>>> = const { RefCell::new(None) };
}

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

/// Option+1 through Option+9 click whichever icon currently occupies that position in the
/// taskbar (pinned apps first, in pin order, then running-but-unpinned apps) — position-
/// based like Windows' own Win+1..9, not tied to a fixed app, so it stays correct as pins
/// change. Literally a click, via `performClick` — see `activate_slot`.
///
/// Uses a `CGEventTap`, not `NSEvent`'s global monitor: the monitor only *observes* events,
/// it can't stop them reaching whatever app is focused, so Option+1..9 would still also type
/// the usual special character (¡, ™, £, ...) into it. An event tap's callback can return
/// null to consume the keystroke instead of passing it through, which is what actually
/// suppresses that. Same permission this project already relies on for the AX side
/// (`AXIsProcessTrusted`) gates event taps too, so this doesn't need a separate grant beyond
/// Accessibility.
///
/// The tap gets a dedicated thread with its own run loop rather than sharing the main one.
/// An active tap whose callback doesn't return within roughly a second is torn down by the
/// window server, and the main run loop is also the thread that rebuilds the bar, loads app
/// icons and scans `/Applications` for the apps menu — any one of which can outlast that
/// deadline, as can a wake from sleep. Off here, none of that work can starve the callback.
/// The callback already hops to the main queue before touching AppKit or taskbar state
/// (`activate_slot`, `open_apps_menu`), so which thread it fires on changes nothing about
/// the handlers themselves.
pub fn install() {
    // Failing to install the hotkeys leaves the bar itself perfectly usable, so — same
    // posture as the missing-tap case inside `run_tap_loop` — this stays quiet rather than
    // taking the process down.
    let _ = std::thread::Builder::new()
        .name("kock-hotkeys".to_owned())
        .spawn(run_tap_loop);
}

/// Owns the tap for the life of the process: creates it, pumps its run loop, and never
/// returns.
fn run_tap_loop() {
    let mask: u64 = (1 << CGEventType::KeyDown.0) | (1 << CGEventType::FlagsChanged.0);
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

    // Bail rather than fall through to `CFRunLoop::run` if either of these fails: with no
    // source attached the run loop has nothing to wait on, so it would return immediately
    // and drop the tap on the way out of this function — a silently dead tap that still
    // shows up as installed.
    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&tap), 0) else {
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        return;
    };
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
    CGEvent::tap_enable(&tap, true);
    TAP.with(|t| *t.borrow_mut() = Some(tap));

    CFRunLoop::run();
}

unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: NonNull<CGEvent>,
    _user_info: *mut c_void,
) -> *mut CGEvent {
    // This thread has no AppKit event loop draining a pool for it the way the main thread
    // does, so it brings its own — otherwise anything that autoreleases down in here would
    // have nowhere to go.
    autoreleasepool(|_| handle_event(event_type, event))
}

fn handle_event(event_type: CGEventType, event: NonNull<CGEvent>) -> *mut CGEvent {
    // Delivered regardless of the event mask, and once one arrives it is delivered *instead
    // of* every subsequent keystroke: a disabled tap is permanently deaf, so without this
    // branch both gestures silently stop working until kock is restarted. Timeouts are
    // the common case (see the deadline discussion on `install`); `TapDisabledByUserInput`
    // is the window server dropping the tap for its own reasons. Either way the answer is
    // the same — turn it back on.
    if event_type == CGEventType::TapDisabledByTimeout
        || event_type == CGEventType::TapDisabledByUserInput
    {
        TAP.with(|t| {
            if let Some(tap) = t.borrow().as_ref() {
                CGEvent::tap_enable(tap, true);
            }
        });
        // Whatever the keyboard did while the tap was deaf is unknowable, and a missed
        // Option release would leave the gesture armed — so the next unrelated modifier
        // release, minutes later, would pop the apps menu open out of nowhere.
        OPTION_TAP_CANDIDATE.with(|c| *c.borrow_mut() = false);
        return event.as_ptr();
    }

    let cg_event = unsafe { event.as_ref() };
    let flags = CGEvent::flags(Some(cg_event));

    if event_type == CGEventType::FlagsChanged {
        handle_flags_changed(flags);
        return event.as_ptr();
    }

    if flags.contains(CGEventFlags::MaskAlternate) {
        // Any real keystroke while Option is down (digit combo or not) means this hold was
        // never a bare tap — see `handle_flags_changed`.
        OPTION_TAP_CANDIDATE.with(|c| *c.borrow_mut() = false);

        let keycode =
            CGEvent::integer_value_field(Some(cg_event), CGEventField::KeyboardEventKeycode);
        // Switched off in settings, the keystroke passes through untouched and types its
        // usual character.
        let digit = DIGIT_KEYCODES.iter().find(|&&(kc, _)| kc == keycode);
        if let Some(&(_, digit)) = digit.filter(|_| crate::settings::digit_hotkeys_enabled()) {
            // This callback runs on the tap thread, so hop onto the main thread before
            // touching AppKit/taskbar state — same discipline as everywhere else in this
            // codebase.
            DispatchQueue::main().exec_async(move || activate_slot(digit as usize));
            return std::ptr::null_mut();
        }
    }

    event.as_ptr()
}

/// Option tapped alone (pressed and released with no other key or modifier joining in)
/// pops the Applications menu open, focused straight in its search field — same menu, same
/// position, as clicking the Applications button itself (`open_apps_menu` below reuses that
/// exact button as the anchor), just reachable without moving the mouse to the corner of the
/// bar first.
fn handle_flags_changed(flags: CGEventFlags) {
    let option_only = (flags & ALL_MODIFIERS) == CGEventFlags::MaskAlternate;
    // Never armed while switched off in settings, so the release below has nothing to fire.
    if option_only && crate::settings::option_tap_enabled() {
        OPTION_TAP_CANDIDATE.with(|c| *c.borrow_mut() = true);
    } else if flags.contains(CGEventFlags::MaskAlternate) {
        // Option still down, but now combined with some other modifier too.
        OPTION_TAP_CANDIDATE.with(|c| *c.borrow_mut() = false);
    } else {
        // Every modifier just let go — if Option was still tracked as a bare-tap candidate,
        // this release is what completes the gesture.
        let was_candidate = OPTION_TAP_CANDIDATE.with(|c| c.replace(false));
        if was_candidate {
            DispatchQueue::main().exec_async(open_apps_menu);
        }
    }
}

fn open_apps_menu() {
    let Some(button) = crate::APPS_BUTTON.with(|b| b.borrow().clone()) else {
        return;
    };
    // `performClick` — not calling `apps_menu::show` directly — routes this through the exact
    // same target/action dispatch a real mouse click on the button uses, rather than a second,
    // hand-rolled call path that merely *intended* to match it. That's what a plain function
    // call from here can't structurally guarantee.
    unsafe { button.performClick(None) };
}

/// Clicks the icon sitting at that position rather than re-deciding what the shortcut should
/// do — same reasoning as `open_apps_menu` above, and the reason Option+N inherits every rule
/// `buttonClicked:` has (raise, launch, and click-the-active-app-to-minimize) instead of
/// drifting from them as one side gains behaviour the other doesn't.
///
/// Counting `BUTTONS` (what's rendered) rather than `taskbar::slots()` (what's current) also
/// makes the shortcut agree with what the user is looking at when a poll cycle lands
/// mid-keystroke: N always means the Nth icon on the bar.
fn activate_slot(one_based_index: usize) {
    let Some(button) = crate::BUTTONS.with(|b| b.borrow().get(one_based_index - 1).cloned()) else {
        return;
    };
    unsafe { button.performClick(None) };
}
