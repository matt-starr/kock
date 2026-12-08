use std::collections::HashSet;

use objc2_foundation::{NSBundle, NSString};

pub struct InstalledApp {
    pub bundle_id: String,
    pub name: String,
}

/// Scans the well-known Applications folders for `.app` bundles. Doesn't use Launch
/// Services (`LSCopyAllApplicationURLs` etc.) — those are older/partly-deprecated APIs, and a
/// plain directory scan covers the vast majority of installed apps for a lot less surface
/// area. Apps installed somewhere nonstandard won't show up here.
pub fn installed_apps() -> Vec<InstalledApp> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dirs = [
        "/Applications".to_string(),
        "/System/Applications".to_string(),
        format!("{home}/Applications"),
    ];

    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("app") {
                continue;
            }
            let Some(path_str) = path.to_str() else {
                continue;
            };
            let Some(bundle) = NSBundle::bundleWithPath(&NSString::from_str(path_str)) else {
                continue;
            };
            let Some(bundle_id) = bundle.bundleIdentifier().map(|s| s.to_string()) else {
                continue;
            };
            if !seen.insert(bundle_id.clone()) {
                continue;
            }
            let name = display_name(&bundle, &path);
            apps.push(InstalledApp { bundle_id, name });
        }
    }

    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

fn display_name(bundle: &NSBundle, path: &std::path::Path) -> String {
    for key in ["CFBundleDisplayName", "CFBundleName"] {
        let name = bundle
            .objectForInfoDictionaryKey(&NSString::from_str(key))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|s| s.to_string());
        if let Some(name) = name {
            return name;
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}
