use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Instant;

use accessibility_sys::{
    kAXApplicationActivatedNotification, kAXErrorNoValue, kAXErrorSuccess,
    kAXFocusedWindowChangedNotification, kAXMinimizedAttribute, kAXPositionAttribute,
    kAXSizeAttribute, kAXSubroleAttribute, kAXTitleAttribute, kAXTitleChangedNotification,
    kAXTrustedCheckOptionPrompt, kAXUIElementDestroyedNotification, kAXValueTypeCGPoint,
    kAXValueTypeCGSize, kAXWindowCreatedNotification, kAXWindowDeminiaturizedNotification,
    kAXWindowMiniaturizedNotification, kAXWindowsAttribute, error_string, AXError,
    AXIsProcessTrustedWithOptions, AXObserverAddNotification, AXObserverCreate,
    AXObserverGetRunLoopSource, AXObserverRef, AXUIElementCopyAttributeValue,
    AXUIElementCreateApplication, AXUIElementRef, AXUIElementSetAttributeValue,
    AXUIElementSetMessagingTimeout, AXValueGetValue, AXValueRef,
};
use block2::RcBlock;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::runloop::{CFRunLoop, CFRunLoopSource, CFRunLoopTimer};
use core_foundation::string::CFString;
use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use core_foundation_sys::date::CFAbsoluteTimeGetCurrent;
use core_foundation_sys::runloop::{
    kCFRunLoopDefaultMode, CFRunLoopTimerContext, CFRunLoopTimerRef,
};
use core_foundation_sys::string::CFStringRef;
use core_graphics_types::geometry::{CGPoint, CGSize};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSNotification, NSString as ObjcNSString};
use oslog::OsLog;

// AX calls are synchronous IPC into the target app. 250ms keeps a hung/slow app from
// hanging axrecon itself; every timeout is logged with the offending app's name.
const AX_MESSAGING_TIMEOUT_SECONDS: f32 = 0.25;

// Reconciliation poll interval — the source of truth per the Phase 1 design: AX/NSWorkspace
// notifications are hints, this snapshot is what actually keeps `watches` correct.
const SNAPSHOT_INTERVAL_SECONDS: f64 = 30.0;

// `log stream --predicate 'subsystem == "com.axrecon.recon"'` picks up everything below,
// split into categories so it can also be filtered per-category.
const LOG_SUBSYSTEM: &str = "com.axrecon.recon";
static LOG_WORKSPACE: LazyLock<OsLog> = LazyLock::new(|| OsLog::new(LOG_SUBSYSTEM, "workspace"));
static LOG_AX: LazyLock<OsLog> = LazyLock::new(|| OsLog::new(LOG_SUBSYSTEM, "ax"));
static LOG_OBSERVER: LazyLock<OsLog> = LazyLock::new(|| OsLog::new(LOG_SUBSYSTEM, "observer"));
static LOG_SNAPSHOT: LazyLock<OsLog> = LazyLock::new(|| OsLog::new(LOG_SUBSYSTEM, "snapshot"));

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

// Elapsed time since axrecon started, in milliseconds. Not a "true" latency (AX notifications
// carry no timestamp of when the underlying state actually changed) — it's a correlation key:
// diff two of these to see how long something took, or line an observer event up against the
// snapshot poll that should have covered the same change.
fn elapsed_ms() -> u128 {
    START.elapsed().as_millis()
}

// One live AXObserver per watched PID, keyed by pid so launch/terminate notifications can
// add/remove entries. Rc<RefCell<_>> because it's shared between the startup enumeration,
// the two NSWorkspace notification blocks, and the snapshot timer — all on the main thread,
// so no locking needed.
type Watches = Rc<RefCell<HashMap<i32, AxWatch>>>;

struct AxWatch {
    observer: AXObserverRef,
    run_loop_source: CFRunLoopSource,
    context: *mut AxContext,
}

struct AxContext {
    pid: i32,
    name: String,
}

fn main() {
    let trusted = check_accessibility_permission();
    println!("accessibility trusted: {trusted}");
    LOG_WORKSPACE.info(&format!("t={}ms accessibility trusted={trusted}", elapsed_ms()));

    let watches: Watches = Rc::new(RefCell::new(HashMap::new()));

    let workspace = NSWorkspace::sharedWorkspace();
    list_running_apps(&workspace, &watches);
    subscribe_workspace_notifications(&workspace, &watches);
    schedule_snapshot_timer(&watches);

    println!(
        "watching {} app(s); snapshot every {}s; Ctrl-C to stop",
        watches.borrow().len(),
        SNAPSHOT_INTERVAL_SECONDS as u64
    );
    CFRunLoop::run_current();
}

fn list_running_apps(workspace: &NSWorkspace, watches: &Watches) {
    for app in workspace.runningApplications().iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        log_app("enum", &app);
        let name = app.localizedName().map(|s| s.to_string()).unwrap_or_default();
        process_app(app.processIdentifier(), &name, watches);
    }
}

fn process_app(pid: i32, app_name: &str, watches: &Watches) {
    let app_element = unsafe { AXUIElementCreateApplication(pid) };
    if app_element.is_null() {
        LOG_AX.error(&format!(
            "t={}ms {app_name} (pid={pid}): AXUIElementCreateApplication returned null",
            elapsed_ms()
        ));
        return;
    }
    set_messaging_timeout(app_element, app_name);

    dump_windows(app_element, pid, app_name);
    start_observer(app_element, pid, app_name, watches);

    unsafe { CFRelease(app_element as CFTypeRef) };
}

fn dump_windows(app_element: AXUIElementRef, pid: i32, app_name: &str) {
    // Chromium/Electron apps (Slack, Obsidian, ...) don't populate their AX tree until
    // this private attribute is set — see if it changes anything, per app.
    let before = window_count(app_element);
    let manual_ok = enable_manual_accessibility(app_element, app_name);

    let mut after = window_count(app_element);
    if manual_ok && after.unwrap_or(0) == 0 {
        // The flag lands async: Chromium syncs its AX tree over to the browser process
        // on its own schedule, not synchronously with the attribute write. Poll briefly.
        for attempt in 1..=5 {
            std::thread::sleep(std::time::Duration::from_millis(400));
            after = window_count(app_element);
            LOG_AX.debug(&format!(
                "t={}ms {app_name} (pid={pid}): post-AXManualAccessibility retry {attempt} -> {after:?} window(s)",
                elapsed_ms()
            ));
            if after.unwrap_or(0) > 0 {
                break;
            }
        }
    }
    if before != after {
        LOG_AX.info(&format!(
            "t={}ms {app_name} (pid={pid}): AXManualAccessibility changed window count {before:?} -> {after:?}",
            elapsed_ms()
        ));
    }

    match copy_attribute(app_element, kAXWindowsAttribute) {
        Ok(windows) => {
            let array_ref = windows.as_concrete_TypeRef() as CFArrayRef;
            let count = unsafe { CFArrayGetCount(array_ref) };
            LOG_AX.info(&format!("t={}ms {app_name} (pid={pid}): {count} window(s)", elapsed_ms()));
            for i in 0..count {
                // Borrowed from the array (still owned by `windows`, which outlives this
                // loop) — no extra retain needed since we don't hold onto it past here.
                let window = unsafe { CFArrayGetValueAtIndex(array_ref, i) } as AXUIElementRef;
                set_messaging_timeout(window, app_name);
                dump_window(window, app_name);
            }
        }
        Err(err) => {
            LOG_AX.error(&format!(
                "t={}ms {app_name} (pid={pid}): kAXWindowsAttribute failed: {} ({err})",
                elapsed_ms(),
                error_string(err)
            ));
        }
    }
}

fn window_count(app_element: AXUIElementRef) -> Option<isize> {
    let windows = copy_attribute(app_element, kAXWindowsAttribute).ok()?;
    Some(unsafe { CFArrayGetCount(windows.as_concrete_TypeRef() as CFArrayRef) as isize })
}

fn enable_manual_accessibility(app_element: AXUIElementRef, app_name: &str) -> bool {
    // Two undocumented/semi-documented attributes claimed (in different corners of the
    // AX community) to force Chromium/Electron to build its AX tree. Try both, log each.
    let manual_ok = set_bool_attribute(app_element, "AXManualAccessibility", app_name);
    let enhanced_ok = set_bool_attribute(app_element, "AXEnhancedUserInterface", app_name);
    manual_ok || enhanced_ok
}

fn set_bool_attribute(app_element: AXUIElementRef, attribute: &str, app_name: &str) -> bool {
    let attr = CFString::new(attribute);
    let value = CFBoolean::true_value();
    let err = unsafe {
        AXUIElementSetAttributeValue(
            app_element,
            attr.as_concrete_TypeRef(),
            value.as_concrete_TypeRef() as CFTypeRef,
        )
    };
    if err != kAXErrorSuccess {
        LOG_AX.debug(&format!(
            "t={}ms {app_name}: {attribute} set failed: {} ({err})",
            elapsed_ms(),
            error_string(err)
        ));
        return false;
    }
    true
}

const AX_NOTIFICATIONS: [&str; 7] = [
    kAXWindowCreatedNotification,
    kAXUIElementDestroyedNotification,
    kAXTitleChangedNotification,
    kAXWindowMiniaturizedNotification,
    kAXWindowDeminiaturizedNotification,
    kAXFocusedWindowChangedNotification,
    kAXApplicationActivatedNotification,
];

fn start_observer(app_element: AXUIElementRef, pid: i32, app_name: &str, watches: &Watches) {
    if watches.borrow().contains_key(&pid) {
        return;
    }

    let mut observer: AXObserverRef = std::ptr::null_mut();
    let err = unsafe { AXObserverCreate(pid, ax_observer_callback, &mut observer) };
    if err != kAXErrorSuccess || observer.is_null() {
        LOG_OBSERVER.error(&format!(
            "t={}ms {app_name} (pid={pid}): AXObserverCreate failed: {} ({err})",
            elapsed_ms(),
            error_string(err)
        ));
        return;
    }

    // Own this on the heap and hand out a raw pointer as the observer callback's refcon —
    // C callbacks can't capture a Rust closure's environment, so this is how state gets in.
    // Freed in `teardown_observer` when the app quits.
    let context = Box::into_raw(Box::new(AxContext {
        pid,
        name: app_name.to_string(),
    }));

    for notification in AX_NOTIFICATIONS {
        let name = CFString::new(notification);
        let err = unsafe {
            AXObserverAddNotification(
                observer,
                app_element,
                name.as_concrete_TypeRef(),
                context as *mut c_void,
            )
        };
        if err != kAXErrorSuccess {
            LOG_OBSERVER.error(&format!(
                "t={}ms {app_name} (pid={pid}): AXObserverAddNotification({notification}) failed: {} ({err})",
                elapsed_ms(),
                error_string(err)
            ));
        }
    }

    // AXObserverGetRunLoopSource hands back a borrowed ref (the observer owns it) —
    // `wrap_under_get_rule` retains it so our copy is independently valid to remove later.
    let raw_source = unsafe { AXObserverGetRunLoopSource(observer) };
    let run_loop_source = unsafe { CFRunLoopSource::wrap_under_get_rule(raw_source) };
    CFRunLoop::get_current().add_source(&run_loop_source, unsafe { kCFRunLoopDefaultMode });

    LOG_OBSERVER.info(&format!("t={}ms {app_name} (pid={pid}): observer started", elapsed_ms()));

    watches.borrow_mut().insert(
        pid,
        AxWatch {
            observer,
            run_loop_source,
            context,
        },
    );
}

fn teardown_observer(pid: i32, watches: &Watches) {
    let Some(watch) = watches.borrow_mut().remove(&pid) else {
        return;
    };
    CFRunLoop::get_current().remove_source(&watch.run_loop_source, unsafe {
        kCFRunLoopDefaultMode
    });
    let name = unsafe { &(*watch.context).name }.clone();
    unsafe {
        CFRelease(watch.observer as CFTypeRef);
        drop(Box::from_raw(watch.context));
    }
    LOG_OBSERVER.info(&format!("t={}ms {name} (pid={pid}): observer torn down", elapsed_ms()));
}

unsafe extern "C" fn ax_observer_callback(
    _observer: AXObserverRef,
    _element: AXUIElementRef,
    notification: CFStringRef,
    refcon: *mut c_void,
) {
    let ctx = unsafe { &*(refcon as *const AxContext) };
    let note = unsafe { CFString::wrap_under_get_rule(notification) };
    LOG_OBSERVER.info(&format!(
        "t={}ms {} (pid={}): {note}",
        elapsed_ms(),
        ctx.name,
        ctx.pid
    ));
}

fn dump_window(window: AXUIElementRef, app_name: &str) {
    let title = copy_string(window, kAXTitleAttribute);
    let subrole = copy_string(window, kAXSubroleAttribute);
    let minimized = copy_bool(window, kAXMinimizedAttribute);
    let position = copy_point(window, kAXPositionAttribute);
    let size = copy_size(window, kAXSizeAttribute);
    LOG_AX.info(&format!(
        "t={}ms [{app_name}] title={title:?} subrole={subrole:?} minimized={minimized:?} position={position:?} size={size:?}",
        elapsed_ms()
    ));
}

fn set_messaging_timeout(element: AXUIElementRef, app_name: &str) {
    let err = unsafe { AXUIElementSetMessagingTimeout(element, AX_MESSAGING_TIMEOUT_SECONDS) };
    if err != kAXErrorSuccess {
        LOG_AX.error(&format!(
            "t={}ms {app_name}: AXUIElementSetMessagingTimeout failed: {} ({err})",
            elapsed_ms(),
            error_string(err)
        ));
    }
}

fn copy_attribute(element: AXUIElementRef, attribute: &str) -> Result<CFType, AXError> {
    let attr_name = CFString::new(attribute);
    let mut value: CFTypeRef = std::ptr::null();
    let err = unsafe {
        AXUIElementCopyAttributeValue(element, attr_name.as_concrete_TypeRef(), &mut value)
    };
    if err != kAXErrorSuccess {
        return Err(err);
    }
    if value.is_null() {
        return Err(kAXErrorNoValue);
    }
    // "Copy" in the name means Core Foundation's "Create" ownership rule: we already
    // hold a +1 on `value`, so wrap (not retain-and-wrap) to avoid an over-release later.
    Ok(unsafe { CFType::wrap_under_create_rule(value) })
}

fn copy_string(element: AXUIElementRef, attribute: &str) -> Option<String> {
    copy_attribute(element, attribute)
        .ok()?
        .downcast_into::<CFString>()
        .map(|s| s.to_string())
}

fn copy_bool(element: AXUIElementRef, attribute: &str) -> Option<bool> {
    copy_attribute(element, attribute)
        .ok()?
        .downcast_into::<CFBoolean>()
        .map(bool::from)
}

fn copy_point(element: AXUIElementRef, attribute: &str) -> Option<CGPoint> {
    let value = copy_attribute(element, attribute).ok()?;
    let value_ref = value.as_concrete_TypeRef() as AXValueRef;
    let mut point = CGPoint { x: 0.0, y: 0.0 };
    let ok = unsafe {
        AXValueGetValue(value_ref, kAXValueTypeCGPoint, &mut point as *mut _ as *mut c_void)
    };
    ok.then_some(point)
}

fn copy_size(element: AXUIElementRef, attribute: &str) -> Option<CGSize> {
    let value = copy_attribute(element, attribute).ok()?;
    let value_ref = value.as_concrete_TypeRef() as AXValueRef;
    let mut size = CGSize { width: 0.0, height: 0.0 };
    let ok = unsafe {
        AXValueGetValue(value_ref, kAXValueTypeCGSize, &mut size as *mut _ as *mut c_void)
    };
    ok.then_some(size)
}

fn subscribe_workspace_notifications(workspace: &NSWorkspace, watches: &Watches) {
    let center = workspace.notificationCenter();

    // `NSWorkspace` posts these on the main thread's run loop, not a background queue —
    // hence `queue: None` (deliver on the thread that's currently pumping the run loop)
    // and the `CFRunLoop::run_current()` below to actually keep that pump turning.
    let launch_watches = Rc::clone(watches);
    let launch_block = RcBlock::new(move |note: NonNull<NSNotification>| {
        let note = unsafe { note.as_ref() };
        if let Some(app) = notification_app(note) {
            log_app("launch", &app);
            if app.activationPolicy() == NSApplicationActivationPolicy::Regular {
                let name = app.localizedName().map(|s| s.to_string()).unwrap_or_default();
                process_app(app.processIdentifier(), &name, &launch_watches);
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

    let terminate_watches = Rc::clone(watches);
    let terminate_block = RcBlock::new(move |note: NonNull<NSNotification>| {
        let note = unsafe { note.as_ref() };
        if let Some(app) = notification_app(note) {
            log_app("terminate", &app);
            teardown_observer(app.processIdentifier(), &terminate_watches);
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
    // Leaking the block/observer tokens is fine here: axrecon runs for the process
    // lifetime and never tears these down.
    std::mem::forget(terminate_block);
}

// Fires every `SNAPSHOT_INTERVAL_SECONDS`. This is the authoritative half of the
// "observers are hints, poll is truth" design: it re-derives app/window state from
// scratch, starts observers for anything a dropped launch notification missed, and
// tears down watches for anything a dropped terminate notification left dangling.
fn schedule_snapshot_timer(watches: &Watches) {
    let info = Box::into_raw(Box::new(Rc::clone(watches))) as *mut c_void;
    let mut context = CFRunLoopTimerContext {
        version: 0,
        info,
        retain: None,
        release: None,
        copyDescription: None,
    };
    let fire_date = unsafe { CFAbsoluteTimeGetCurrent() } + SNAPSHOT_INTERVAL_SECONDS;
    let timer = CFRunLoopTimer::new(
        fire_date,
        SNAPSHOT_INTERVAL_SECONDS,
        0,
        0,
        snapshot_timer_callback,
        &mut context,
    );
    // CFRunLoopAddTimer takes its own retain on `timer`, so we don't need to leak our
    // reference — it drops (and releases its +1) at the end of this function while the
    // run loop's own reference keeps the timer alive and firing.
    CFRunLoop::get_current().add_timer(&timer, unsafe { kCFRunLoopDefaultMode });
}

extern "C" fn snapshot_timer_callback(_timer: CFRunLoopTimerRef, info: *mut c_void) {
    let watches = unsafe { &*(info as *const Watches) };
    run_snapshot(watches);
}

fn run_snapshot(watches: &Watches) {
    LOG_SNAPSHOT.info(&format!("t={}ms snapshot: begin", elapsed_ms()));

    let workspace = NSWorkspace::sharedWorkspace();
    let mut live_pids = HashSet::new();
    for app in workspace.runningApplications().iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        let pid = app.processIdentifier();
        live_pids.insert(pid);
        let name = app.localizedName().map(|s| s.to_string()).unwrap_or_default();
        // Re-derives windows and, if `watches` is missing this pid (e.g. a dropped
        // launch notification), starts an observer for it right here.
        process_app(pid, &name, watches);
    }

    let stale: Vec<i32> = watches
        .borrow()
        .keys()
        .filter(|pid| !live_pids.contains(pid))
        .copied()
        .collect();
    for pid in stale {
        LOG_SNAPSHOT.info(&format!(
            "t={}ms snapshot: pid={pid} no longer running, tearing down (dropped terminate notification?)",
            elapsed_ms()
        ));
        teardown_observer(pid, watches);
    }

    LOG_SNAPSHOT.info(&format!(
        "t={}ms snapshot: end, watching {} app(s)",
        elapsed_ms(),
        watches.borrow().len()
    ));
}

fn notification_app(note: &NSNotification) -> Option<objc2::rc::Retained<NSRunningApplication>> {
    let user_info = note.userInfo()?;
    let key: &ObjcNSString = unsafe { objc2_app_kit::NSWorkspaceApplicationKey };
    let obj = user_info.objectForKey(key)?;
    obj.downcast::<NSRunningApplication>().ok()
}

fn log_app(tag: &str, app: &NSRunningApplication) {
    let pid = app.processIdentifier();
    let name = app.localizedName().map(|s| s.to_string());
    let bundle_id = app.bundleIdentifier().map(|s| s.to_string());
    LOG_WORKSPACE.info(&format!(
        "t={}ms [{tag}] pid={pid} name={name:?} bundle_id={bundle_id:?}",
        elapsed_ms()
    ));
}

/// Calls into ApplicationServices; if untrusted and this is the first run under this
/// signing identity/path, macOS shows the "axrecon would like to control this computer"
/// prompt and the grant is recorded against that identity+path pair.
fn check_accessibility_permission() -> bool {
    // kAXTrustedCheckOptionPrompt is a CFStringRef *static* exported by the framework — we
    // don't own it, so `wrap_under_get_rule` bumps the retain count instead of assuming we
    // already hold a +1 (the "Create"-rule case `wrap_under_create_rule` would double-free here).
    let prompt_key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
    let options: CFDictionary<CFString, CFBoolean> =
        CFDictionary::from_CFType_pairs(&[(prompt_key, CFBoolean::true_value())]);

    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) }
}
