use accessibility_sys::{
    kAXErrorNoValue, kAXErrorSuccess, kAXFrontmostAttribute, kAXMinimizedAttribute,
    kAXRaiseAction, kAXSubroleAttribute, kAXTitleAttribute, kAXWindowsAttribute, AXError,
    AXUIElementCopyAttributeValue, AXUIElementCreateApplication, AXUIElementPerformAction,
    AXUIElementRef, AXUIElementSetAttributeValue,
};
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::string::CFString;
use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation_sys::base::{CFRelease, CFRetain, CFTypeRef};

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

// Blocking IPC into the target app, same as every other function in this module — callers
// must run this on the AX serial queue, never the main thread.
pub fn raise(pid: i32, window_id: u32) {
    let app_element = unsafe { AXUIElementCreateApplication(pid) };
    if app_element.is_null() {
        return;
    }

    let attr = CFString::new(kAXFrontmostAttribute);
    let value = CFBoolean::true_value();
    unsafe {
        AXUIElementSetAttributeValue(
            app_element,
            attr.as_concrete_TypeRef(),
            value.as_concrete_TypeRef() as CFTypeRef,
        )
    };
    unsafe { CFRelease(app_element as CFTypeRef) };

    for window in windows_for_pid(pid) {
        if self::window_id(window) == Some(window_id) {
            let action = CFString::new(kAXRaiseAction);
            unsafe { AXUIElementPerformAction(window, action.as_concrete_TypeRef()) };
        }
        release_window(window);
    }
}
