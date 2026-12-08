//! Physical key state and exclusive script-owned suppression leases.
use crate::InputError;
use smu_core::KeyCode;
use std::collections::BTreeMap;
use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};

const KEY_COUNT: usize = 258;

#[derive(Debug)]
pub struct PhysicalKeys {
    down: [AtomicBool; KEY_COUNT],
    // None means the owner ended while the key was down: consume its remaining
    // physical repeats and release, without allowing a new owner until key-up.
    captures: Mutex<BTreeMap<KeyCode, Option<usize>>>,
}

impl Default for PhysicalKeys {
    fn default() -> Self {
        Self {
            down: std::array::from_fn(|_| AtomicBool::new(false)),
            captures: Mutex::new(BTreeMap::new()),
        }
    }
}

impl PhysicalKeys {
    fn captures(&self) -> MutexGuard<'_, BTreeMap<KeyCode, Option<usize>>> {
        self.captures.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn is_down(&self, key: KeyCode) -> bool {
        self.down.get(key.raw() as usize).is_some_and(|state| state.load(Ordering::Acquire))
    }

    /// Only pass hardware-originated state here. Returns whether to suppress delivery.
    pub(crate) fn observe(&self, key: KeyCode, down: bool) -> bool {
        let mut captures = self.captures();
        if let Some(state) = self.down.get(key.raw() as usize) {
            state.store(down, Ordering::Release);
        }
        let suppressed = captures.contains_key(&key);
        if !down && captures.get(&key) == Some(&None) {
            captures.remove(&key);
        }
        suppressed
    }

    pub(crate) fn acquire(&self, owner: usize, key: KeyCode) -> Result<(), InputError> {
        let mut captures = self.captures();
        if let Some(existing) = captures.get(&key) {
            return if *existing == Some(owner) {
                Ok(())
            } else {
                Err(InputError::new(
                    "key is already captured by another execution or awaiting physical release",
                ))
            };
        }
        if self.is_down(key) {
            return Err(InputError::retryable("release the physical key before capturing it"));
        }
        captures.insert(key, Some(owner));
        drop(captures);
        Ok(())
    }

    pub(crate) fn release_owner(&self, owner: usize) {
        self.captures().retain(|key, current| {
            if *current != Some(owner) {
                return true;
            }
            if self.is_down(*key) {
                *current = None;
                true
            } else {
                false
            }
        });
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn captured_keys(&self) -> Vec<KeyCode> {
        self.captures().keys().copied().collect()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn has_captures(&self) -> bool {
        !self.captures().is_empty()
    }

    pub(crate) fn owns_capture(&self, owner: usize, key: KeyCode) -> bool {
        self.captures().get(&key) == Some(&Some(owner))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn invalidate_captures(&self) {
        self.captures().retain(|key, current| {
            if self.is_down(*key) {
                *current = None;
                true
            } else {
                false
            }
        });
    }

    pub(crate) fn clear(&self) {
        let mut captures = self.captures();
        captures.clear();
        for state in &self.down {
            state.store(false, Ordering::Release);
        }
        drop(captures);
    }
}

/// Initial capture support is intentionally limited to non-modifier keyboard keys.
/// Modifier aliases, lock state and mouse button state need separate policies.
pub const fn capture_key_supported(key: KeyCode) -> bool {
    matches!(key.raw(), 0x08 | 0x09 | 0x0D | 0x1B | 0x20..=0x28 | 0x2D..=0x2E |
        0x30..=0x39 | 0x41..=0x5A | 0x60..=0x6F | 0x70..=0x87 | 0xBA..=0xC0 | 0xDB..=0xDF)
}

#[cfg(test)]
mod tests {
    use super::*;
    const E: KeyCode = KeyCode::new(0x45);
    #[test]
    fn capture_keeps_physical_state_independent_of_delivery() {
        let state = PhysicalKeys::default();
        assert!(state.acquire(1, E).is_ok());
        assert!(state.observe(E, true));
        assert!(state.is_down(E));
        assert!(state.observe(E, true)); // autorepeat
        assert!(!state.observe(KeyCode::A, true));
        assert!(state.observe(E, false));
        assert!(!state.is_down(E));
        assert!(state.observe(E, true));
        state.release_owner(1);
        assert!(state.acquire(2, E).is_err());
        assert!(state.observe(E, true));
        assert!(state.observe(E, false));
        assert!(state.acquire(2, E).is_ok());
        state.release_owner(2);
        assert!(!state.observe(E, true));
    }
    #[test]
    fn capture_is_exclusive_and_cannot_begin_mid_press() {
        let state = PhysicalKeys::default();
        assert!(!state.observe(E, true));
        assert!(state.acquire(1, E).is_err());
        assert!(!state.observe(E, false));
        assert!(state.acquire(1, E).is_ok());
        assert!(state.acquire(1, E).is_ok());
        assert!(state.acquire(2, E).is_err());
        state.release_owner(2);
        assert!(state.observe(E, true));
        state.clear();
        assert!(!state.is_down(E));
        assert!(!state.observe(E, true));
        assert!(capture_key_supported(E));
        assert!(!capture_key_supported(KeyCode::SHIFT));
    }
}
