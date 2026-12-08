use std::time::Duration;

use accessibility_sys::{
    AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt,
};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use dispatch2::DispatchQueue;

// How often to look again while waiting for the user to flip the switch in System Settings.
// Cheap (one call into the TCC cache), so it can be short enough to feel immediate.
const RECHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Makes sure kock has the Accessibility permission, asking for it if not. Returns whether it
/// already had it.
///
/// Without that permission every AX call fails, which shows up as a bar that renders and
/// responds to clicks but never lists a single window — and nothing says why. So when it's
/// missing this raises the system's own "would like to control this computer" dialog, which
/// points at the right pane of System Settings.
///
/// Granting doesn't relaunch the process, and some of what kock sets up at startup silently
/// gives up without the permission (the Option hotkeys' event tap, the AX observers). So when
/// it wasn't trusted, this keeps checking and calls `on_granted` once, on the main thread, the
/// moment it is — letting the caller redo that setup instead of asking the user to restart.
pub fn request_accessibility(on_granted: fn()) -> bool {
    if trusted() {
        return true;
    }

    let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
    let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };

    wait_for_grant(on_granted);
    false
}

fn wait_for_grant(on_granted: fn()) {
    let _ = DispatchQueue::main().after(
        RECHECK_INTERVAL
            .try_into()
            .expect("RECHECK_INTERVAL fits in a DispatchTime delta"),
        move || {
            if trusted() {
                on_granted();
            } else {
                wait_for_grant(on_granted);
            }
        },
    );
}

fn trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}
