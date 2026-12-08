use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;

thread_local! {
    // Loaded from disk lazily on first access, then kept as the single source of truth for
    // the rest of the process's life — every mutation below updates this AND persists it in
    // the same call, so the two never drift apart.
    static PINNED: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

fn storage_path() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME must be set");
    PathBuf::from(home).join("Library/Application Support/kock/pinned.txt")
}

fn load() -> Vec<String> {
    fs::read_to_string(storage_path())
        .map(|contents| parse(&contents))
        .unwrap_or_default()
}

/// One bundle identifier per line; blank lines and surrounding whitespace are ignored.
fn parse(contents: &str) -> Vec<String> {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn save(list: &[String]) {
    let path = storage_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, list.join("\n"));
}

/// Ordered bundle identifiers, oldest pin first — this order is exactly what the taskbar
/// renders pinned icons in: they stay in the order they were pinned, no matter what.
pub fn pinned() -> Vec<String> {
    PINNED.with(|p| p.borrow_mut().get_or_insert_with(load).clone())
}

pub fn is_pinned(bundle_id: &str) -> bool {
    pinned().iter().any(|b| b == bundle_id)
}

pub fn pin(bundle_id: &str) {
    PINNED.with(|p| {
        let mut list = p.borrow_mut().get_or_insert_with(load).clone();
        if !list.iter().any(|b| b == bundle_id) {
            list.push(bundle_id.to_string());
        }
        save(&list);
        *p.borrow_mut() = Some(list);
    });
}

pub fn unpin(bundle_id: &str) {
    PINNED.with(|p| {
        let mut list = p.borrow_mut().get_or_insert_with(load).clone();
        list.retain(|b| b != bundle_id);
        save(&list);
        *p.borrow_mut() = Some(list);
    });
}

pub fn toggle(bundle_id: &str) {
    if is_pinned(bundle_id) {
        unpin(bundle_id);
    } else {
        pin(bundle_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_keeps_pin_order() {
        let list = parse("com.b.app\ncom.a.app\ncom.c.app");
        assert_eq!(list, ["com.b.app", "com.a.app", "com.c.app"]);
    }

    #[test]
    fn parse_skips_blank_lines_and_trims() {
        let list = parse("\n  com.a.app  \n\n\t\ncom.b.app\n");
        assert_eq!(list, ["com.a.app", "com.b.app"]);
    }

    #[test]
    fn parse_of_nothing_is_empty() {
        assert!(parse("").is_empty());
    }

    #[test]
    fn parse_round_trips_what_save_writes() {
        let list = vec!["com.a.app".to_string(), "com.b.app".to_string()];
        assert_eq!(parse(&list.join("\n")), list);
    }
}
