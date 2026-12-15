//! Recent expressions, shown in the panel for one-click resume.
//!
//! An expression lands here when it is committed or discarded while still a
//! valid candidate. Clicking an entry types it at the caret and restores the
//! tracking buffer, so the user can continue the calculation (`1+2` then
//! `+3`, then Tab → `6`).

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

static HISTORY: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MAX: AtomicUsize = AtomicUsize::new(3);

/// Most recent first, deduplicated (re-using an entry moves it to front),
/// truncated to the configured capacity.
pub fn push(expr: String) {
    if expr.is_empty() {
        return;
    }
    let mut list = HISTORY.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|e| e != &expr);
    list.insert(0, expr);
    let max = MAX.load(Ordering::SeqCst).max(1);
    list.truncate(max);
}

pub fn snapshot() -> Vec<String> {
    HISTORY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Entry by display position (0 = most recent). Used by tests and callers
/// that need positional access.
#[allow(dead_code)]
pub fn get(index: usize) -> Option<String> {
    HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(index)
        .cloned()
}

pub fn max_entries() -> usize {
    MAX.load(Ordering::SeqCst)
}

pub fn set_max(n: usize) {
    let n = n.max(1);
    MAX.store(n, Ordering::SeqCst);
    HISTORY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .truncate(n);
}

#[cfg(test)]
mod tests {
    use super::*;

    // All scenarios share the global statics, so they run serially in one
    // #[test] — parallel test threads would corrupt each other's state.
    #[test]
    fn history_lifecycle_runs_serially() {
        HISTORY.lock().unwrap_or_else(|e| e.into_inner()).clear();
        set_max(3);

        // Dedupe: re-pushing moves the entry to the front.
        push("1+2".into());
        push("3*4".into());
        push("1+2".into());
        assert_eq!(snapshot(), vec!["1+2".to_string(), "3*4".to_string()]);

        // Capacity: oldest entry is dropped, newest survives.
        push("5".into());
        push("6".into());
        push("7".into());
        push("8".into());
        assert_eq!(snapshot().len(), 3);
        assert_eq!(snapshot()[0], "8");
        assert_eq!(get(2), Some("6".to_string()));
        assert_eq!(get(3), None);

        // Shrinking max truncates to the newest entries.
        set_max(1);
        assert_eq!(snapshot().len(), 1);
        assert_eq!(snapshot()[0], "8");

        set_max(3);
        HISTORY.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}
