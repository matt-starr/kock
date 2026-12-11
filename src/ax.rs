use std::ffi::c_void;

use accessibility_sys::{
    AXError, AXUIElementCopyAttributeValue, AXUIElementCreateApplication, AXUIElementPerformAction,
    AXUIElementRef, AXUIElementSetAttributeValue, AXValueCreate, AXValueGetValue, AXValueRef,
    AXValueType, kAXErrorNoValue, kAXErrorSuccess, kAXMinimizedAttribute, kAXPositionAttribute,
    kAXRaiseAction, kAXSizeAttribute, kAXSubroleAttribute, kAXTitleAttribute, kAXValueTypeCGPoint,
    kAXValueTypeCGSize, kAXWindowsAttribute,
};
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::string::CFString;
use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation_sys::base::{CFRelease, CFRetain, CFTypeRef};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use objc2_core_foundation::{CGPoint, CGSize};

// Not in any public header — the one private API AeroSpace depends on, and it doesn't
// require disabling SIP. AXUIElementRef itself isn't a stable key across refreshes (a
// fresh AXUIElementCreateApplication call can hand back a different pointer for the same
// window); the CGWindowID this returns is what stays stable and is what we key windows on.
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn _AXUIElementGetWindow(element: AXUIElementRef, out_wid: *mut u32) -> AXError;
}

pub fn window_id(window_element: AXUIElementRef) -> Option<u32> {
    let mut wid: u32 = 0;
    let err = unsafe { _AXUIElementGetWindow(window_element, &mut wid) };
    (err == kAXErrorSuccess).then_some(wid)
}

// Returns each window retained (+1) — the array they're borrowed from is only valid until
// `windows` drops at the end of this function, so each pointer needs its own retain to
// survive past that point. Caller owns that +1 and must CFRelease each one when done.
pub fn windows_for_pid(pid: i32) -> Vec<AXUIElementRef> {
    let app_element = unsafe { AXUIElementCreateApplication(pid) };
    if app_element.is_null() {
        return Vec::new();
    }

    let result = match copy_attribute(app_element, kAXWindowsAttribute) {
        Ok(windows) => {
            let array_ref = windows.as_concrete_TypeRef() as CFArrayRef;
            let count = unsafe { CFArrayGetCount(array_ref) };
            (0..count)
                .map(|i| {
                    let window = unsafe { CFArrayGetValueAtIndex(array_ref, i) } as AXUIElementRef;
                    unsafe { CFRetain(window as CFTypeRef) };
                    window
                })
                .collect()
        }
        Err(_) => Vec::new(),
    };

    unsafe { CFRelease(app_element as CFTypeRef) };
    result
}

pub fn release_window(window_element: AXUIElementRef) {
    unsafe { CFRelease(window_element as CFTypeRef) };
}

pub fn copy_attribute(element: AXUIElementRef, attribute: &str) -> Result<CFType, AXError> {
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
    Ok(unsafe { CFType::wrap_under_create_rule(value) })
}

pub fn copy_string(element: AXUIElementRef, attribute: &str) -> Option<String> {
    copy_attribute(element, attribute)
        .ok()?
        .downcast_into::<CFString>()
        .map(|s| s.to_string())
}

pub fn title(window_element: AXUIElementRef) -> Option<String> {
    copy_string(window_element, kAXTitleAttribute)
}

pub fn subrole(window_element: AXUIElementRef) -> Option<String> {
    copy_string(window_element, kAXSubroleAttribute)
}

pub fn minimized(window_element: AXUIElementRef) -> bool {
    copy_attribute(window_element, kAXMinimizedAttribute)
        .ok()
        .and_then(|v| v.downcast_into::<CFBoolean>())
        .map(bool::from)
        .unwrap_or(false)
}

/// `AXFullScreen`: true while the window is in its own fullscreen Space. Not in
/// `accessibility_sys`, so named here.
pub fn fullscreen(window_element: AXUIElementRef) -> bool {
    copy_attribute(window_element, "AXFullScreen")
        .ok()
        .and_then(|v| v.downcast_into::<CFBoolean>())
        .map(bool::from)
        .unwrap_or(false)
}

pub fn set_minimized(window_element: AXUIElementRef, minimized: bool) {
    let attr = CFString::new(kAXMinimizedAttribute);
    let value = if minimized {
        CFBoolean::true_value()
    } else {
        CFBoolean::false_value()
    };
    unsafe {
        AXUIElementSetAttributeValue(
            window_element,
            attr.as_concrete_TypeRef(),
            value.as_concrete_TypeRef() as CFTypeRef,
        )
    };
}

// AXPosition/AXSize come back wrapped in an `AXValueRef` (a boxed CGPoint/CGSize), not a
// plain number/string like the other attributes here — `AXValueGetValue` unpacks it into the
// raw C struct. `CGPoint`/`CGSize` are `#[repr(C)]` with the same field layout Quartz expects,
// so writing straight into a `&mut T` via a `*mut c_void` is safe.
fn read_ax_value<T: Default>(
    element: AXUIElementRef,
    attribute: &str,
    value_type: AXValueType,
) -> Option<T> {
    let wrapped = copy_attribute(element, attribute).ok()?;
    let ax_value = wrapped.as_concrete_TypeRef() as AXValueRef;
    let mut out = T::default();
    let ok = unsafe { AXValueGetValue(ax_value, value_type, &mut out as *mut T as *mut c_void) };
    ok.then_some(out)
}

fn set_ax_value<T>(element: AXUIElementRef, attribute: &str, value_type: AXValueType, value: &T) {
    let ax_value = unsafe { AXValueCreate(value_type, value as *const T as *const c_void) };
    if ax_value.is_null() {
        return;
    }
    let attr_name = CFString::new(attribute);
    unsafe {
        AXUIElementSetAttributeValue(
            element,
            attr_name.as_concrete_TypeRef(),
            ax_value as CFTypeRef,
        );
        CFRelease(ax_value as CFTypeRef);
    }
}

/// Position and size in the Accessibility API's coordinate space: origin at the *top*-left
/// of the main display, y increasing *downward* — the opposite of AppKit's bottom-left,
/// y-up convention the rest of this app's own UI layout uses. Easy to flip a sign here by
/// accident; there's no compiler check for it, only reasoning it through each time.
pub fn frame(window_element: AXUIElementRef) -> Option<(CGPoint, CGSize)> {
    let position =
        read_ax_value::<CGPoint>(window_element, kAXPositionAttribute, kAXValueTypeCGPoint)?;
    let size = read_ax_value::<CGSize>(window_element, kAXSizeAttribute, kAXValueTypeCGSize)?;
    Some((position, size))
}

// Blocking IPC into the target app, same as every other function in this module — callers
// must run this on the AX serial queue, never the main thread.
pub fn set_frame(window_element: AXUIElementRef, position: CGPoint, size: CGSize) {
    set_ax_value(
        window_element,
        kAXPositionAttribute,
        kAXValueTypeCGPoint,
        &position,
    );
    set_ax_value(window_element, kAXSizeAttribute, kAXValueTypeCGSize, &size);
}

// Blocking IPC into the target app, same as every other function in this module — callers
// must run this on the AX serial queue, never the main thread.
pub fn raise(pid: i32, window_id: u32) {
    for window in windows_for_pid(pid) {
        if self::window_id(window) == Some(window_id) {
            // A minimized window doesn't reliably come to the front from `kAXRaiseAction`
            // alone — it can deminiaturize back at whatever z-position it had when it was
            // minimized, staying behind whatever's currently frontmost instead of on top of
            // it. Explicitly deminiaturizing first, before raising, is what actually brings
            // it forward.
            if self::minimized(window) {
                set_minimized(window, false);
            }
            let action = CFString::new(kAXRaiseAction);
            unsafe { AXUIElementPerformAction(window, action.as_concrete_TypeRef()) };
        }
        release_window(window);
    }

    // Deliberately `NSRunningApplication::activateWithOptions`, not AX's own
    // `kAXFrontmostAttribute` (the previous approach here) — that AX attribute is documented
    // to request frontmost status, but empirically doesn't reliably re-order the app above
    // whatever's currently frontmost, especially right after a window deminiaturizes. This is
    // the same Cocoa-level activation call `taskbar::launch` uses for the already-running
    // case, and it's what actually forces the app (and now-restored window) to the top. Run
    // after raising/deminiaturizing the window above so it has something on-screen to become
    // key when activation lands.
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
    }
}
