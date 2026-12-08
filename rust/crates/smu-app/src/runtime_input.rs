use smu_core::{Hotkey, KeyCode};
use smu_input::{HotkeyMatch, KeyState, is_hotkey_pressed};

pub fn hotkey_pressed(input: &dyn KeyState, hotkey: Hotkey) -> bool {
    let key = hotkey.key();
    if matches!(key, KeyCode::MOUSE_WHEEL_UP | KeyCode::MOUSE_WHEEL_DOWN) {
        let event = input.consume_next_transient_input();
        if event.is_some() {
            // A wheel pulse has no physical key-up. Re-evaluate the latch immediately
            // rather than waiting for the next foreground deadline.
            input.wake_input_waiters();
        }
        return event == Some(key);
    }
    is_hotkey_pressed(input, hotkey, HotkeyMatch::Loose)
}

/// Input and configuration wakeups, with a deadline for foreground/target state.
/// A backend without working hooks retains the original 2 ms fallback.
pub fn wait_for_hotkey(input: &dyn KeyState, sequence: Option<u64>, deadline: std::time::Duration) {
    if let Some(sequence) = sequence {
        input.wait_for_input_change(sequence, deadline);
    } else {
        std::thread::sleep(deadline.min(std::time::Duration::from_millis(2)));
    }
}

pub const FOREGROUND_RECHECK: std::time::Duration = std::time::Duration::from_millis(25);

/// Wake the worker only when its run predicate actually changes.
pub fn publish_worker_flag(
    input: &dyn KeyState,
    flag: &std::sync::atomic::AtomicBool,
    value: bool,
) {
    if flag.swap(value, std::sync::atomic::Ordering::AcqRel) != value {
        input.wake_input_waiters();
    }
}
