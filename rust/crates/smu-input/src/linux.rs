//! Native Linux evdev/uinput input backend.
//!
//! Physical state is read passively from `/dev/input/event*`; injection goes through one uinput
//! device named `SMU Native Linux Input`, matching the C++ backend and intentionally excluding that
//! device from physical-state discovery.

use crate::capture::{PhysicalKeys, capture_key_supported};
use crate::{InputError, InputInjector, KeyState};
use evdev::uinput::VirtualDevice;
use evdev::{
    AttributeSet, BusType, Device, EventType, InputEvent, InputId, KeyCode as EvKeyCode,
    RelativeAxisCode, SynchronizationCode, UinputAbsSetup,
};
use smu_core::KeyCode;
use smu_display::linux::WaylandPortalCapture;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, Keysym};

const DEVICE_NAME: &str = "SMU Native Linux Input";
const FORWARDER_NAME: &str = "SMU Native Linux Input Forwarder";
// Stable SMU identities let remappers exclude our output without matching
// the physical keyboard's vendor/product or impersonating another remapper.
const SMU_VENDOR: u16 = 0x534d;
const SMU_OUTPUT_PRODUCT: u16 = 0x4301;
const SMU_FORWARDER_PRODUCT: u16 = 0x4302;
const KEYD_VENDOR: u16 = 0x0fac;
const KEYD_KEYBOARD_PRODUCT: u16 = 0x0ade;
const FORWARDER_SETTLE_TIME: Duration = Duration::from_millis(150);
const EVDEV_KEY_MAX_EXCLUSIVE: u16 = 0x2ff;
const INTERACTIVE_DETECTION_TIMEOUT: Duration = Duration::from_secs(12);
const READER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const INTERACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(25);

const X11_SHIFT_MASK: u8 = 1 << 0;
const X11_MOD1_MASK: u8 = 1 << 3;
const X11_MOD5_MASK: u8 = 1 << 7;
const X11_CANDIDATE_STATES: [u8; 6] = [
    0,
    X11_SHIFT_MASK,
    X11_MOD1_MASK,
    X11_MOD5_MASK,
    X11_SHIFT_MASK | X11_MOD1_MASK,
    X11_SHIFT_MASK | X11_MOD5_MASK,
];
const XK_MODE_SWITCH: Keysym = 0xFF7E;
const XK_ISO_LEVEL3_SHIFT: Keysym = 0xFE03;

#[derive(Clone, Debug, Eq, PartialEq)]
struct X11CharacterKey {
    evdev_key: u16,
    modifier_evdev_keys: Vec<u16>,
}

#[derive(Debug)]
struct SharedInputState {
    running: AtomicBool,
    key_states: PhysicalKeys,
    held_counts: Mutex<BTreeMap<KeyCode, usize>>,
    capture_faulted: AtomicBool,
    pending_binding_input: AtomicU32,
    changes: crate::state::InputChanges,
}

impl SharedInputState {
    fn signal_physical_change(&self) {
        self.changes.signal();
    }

    fn wait_for_change(&self, since: u64, max_wait: Duration) {
        self.changes.wait(since, max_wait);
    }
}

impl Default for SharedInputState {
    fn default() -> Self {
        Self {
            running: AtomicBool::new(false),
            key_states: PhysicalKeys::default(),
            held_counts: Mutex::new(BTreeMap::new()),
            capture_faulted: AtomicBool::new(false),
            pending_binding_input: AtomicU32::new(KeyCode::NONE.raw()),
            changes: crate::state::InputChanges::default(),
        }
    }
}

pub struct EvdevUinputInputDevice {
    shared: Arc<SharedInputState>,
    initialized: AtomicBool,
    virtual_device: Mutex<Option<VirtualDevice>>,
    device_paths: Mutex<Vec<PathBuf>>,
    reader_threads: Mutex<Vec<JoinHandle<()>>>,
    readers: Mutex<Vec<Arc<Mutex<ReaderDevice>>>>,
    capture_transaction: Mutex<()>,
    wayland_portal: Option<Arc<WaylandPortalCapture>>,
}

impl std::fmt::Debug for EvdevUinputInputDevice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EvdevUinputInputDevice")
            .field("initialized", &self.initialized.load(Ordering::Acquire))
            .field("device_paths", &*lock(&self.device_paths))
            .field("wayland_portal", &self.wayland_portal.is_some())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl Default for EvdevUinputInputDevice {
    fn default() -> Self {
        Self {
            shared: Arc::new(SharedInputState::default()),
            initialized: AtomicBool::new(false),
            virtual_device: Mutex::new(None),
            device_paths: Mutex::new(Vec::new()),
            reader_threads: Mutex::new(Vec::new()),
            readers: Mutex::new(Vec::new()),
            capture_transaction: Mutex::new(()),
            wayland_portal: None,
        }
    }
}

impl EvdevUinputInputDevice {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_wayland_portal(mut self, portal: Arc<WaylandPortalCapture>) -> Self {
        self.wayland_portal = Some(portal);
        self
    }

    /// Create the uinput device, discover readable physical keyboard/mouse event devices, and start
    /// passive state-reader workers.
    ///
    /// # Errors
    ///
    /// Returns the platform permission/discovery failure that prevents native Linux input.
    pub fn init(&self) -> Result<(), InputError> {
        if self.initialized.load(Ordering::Acquire) {
            return Ok(());
        }
        if !Path::new("/dev/input").exists() {
            return Err(InputError::new(format!(
                "Linux input backend cannot access /dev/input: {}",
                std::io::Error::last_os_error()
            )));
        }

        let virtual_device = create_virtual_device().map_err(|error| {
            InputError::new(format!(
                "Linux input backend failed to open /dev/uinput: {error}"
            ))
        })?;
        *lock(&self.virtual_device) = Some(virtual_device);
        std::thread::sleep(Duration::from_millis(150));

        let paths = match detect_input_devices() {
            Ok(paths) => paths,
            Err(error) => {
                lock(&self.virtual_device).take();
                return Err(error);
            }
        };

        let mut readers = Vec::new();
        for path in paths {
            let reader = match ReaderDevice::open(path.clone()) {
                Ok(reader) => reader,
                Err(error) => {
                    crate::diagnostics::report_failure(format!(
                        "Cannot open Linux input reader {}: {error}",
                        path.display()
                    ));
                    continue;
                }
            };
            readers.push(Arc::new(Mutex::new(reader)));
        }
        if readers.is_empty() {
            lock(&self.virtual_device).take();
            return Err(InputError::new(
                "Linux input backend could not open any discovered input devices",
            ));
        }
        self.shared.capture_faulted.store(false, Ordering::Release);
        self.shared.running.store(true, Ordering::Release);
        let mut threads = lock(&self.reader_threads);
        let keyd_present = readers.iter().any(|reader| lock(reader).is_keyd_keyboard());
        for reader in &readers {
            // EVIOCGKEY on an upstream, exclusively grabbed keyboard can expose
            // raw held state whose release will never reach a passive reader.
            // With keyd, seed its downstream state; other keyboard sources
            // establish their state from delivered events.
            {
                let mut reader = lock(reader);
                if !keyd_present
                    || reader.is_keyd_keyboard()
                    || !reader.device().is_ok_and(looks_like_keyboard)
                {
                    reader.seed_physical_state(&self.shared);
                }
            }
            let shared = Arc::clone(&self.shared);
            let reader = Arc::clone(reader);
            threads.push(std::thread::spawn(move || reader_thread(&shared, &reader)));
        }
        let known_paths: BTreeSet<_> = readers
            .iter()
            .map(|reader| lock(reader).path.clone())
            .collect();
        *lock(&self.device_paths) = known_paths.iter().cloned().collect();
        let shared = Arc::clone(&self.shared);
        threads.push(std::thread::spawn(move || {
            monitor_capture_topology(&shared, &known_paths);
        }));
        *lock(&self.readers) = readers;
        drop(threads);
        self.initialized.store(true, Ordering::Release);
        Ok(())
    }

    /// Recheck the two output paths after the user changes remapper configuration.
    /// Never grab a physical keyboard or restart a macro during this probe.
    /// # Errors
    /// Returns the remaining device ownership or initialization failure.
    pub fn retry_keyd_compatibility(&self) -> Result<(), InputError> {
        let _transaction = lock(&self.capture_transaction);
        if !self.is_initialized() || self.shared.capture_faulted.load(Ordering::Acquire) {
            return Err(InputError::new("Restart SMU to refresh its input devices."));
        }
        {
            let mut output_guard = lock(&self.virtual_device);
            let output = output_guard
                .as_mut()
                .ok_or_else(|| InputError::new("SMU output is unavailable"))?;
            verify_output_ungrabbed(output)
                .map_err(|error| InputError::new(format!("Synthetic output: {error}")))?;
            drop(output_guard);
        }
        let readers = lock(&self.readers);
        let mut forwarders = Vec::new();
        for reader in readers.iter() {
            let mut reader = lock(reader);
            if reader.grabbed {
                continue;
            }
            if reader.is_keyd_keyboard() || reader.forwarder.is_some() {
                if let Some(forwarder) = reader.forwarder.as_mut() {
                    verify_output_ungrabbed(forwarder)
                        .map_err(|error| InputError::new(format!("Forwarding output: {error}")))?;
                } else {
                    forwarders.push(
                        create_forwarder(
                            reader
                                .device()
                                .map_err(|error| InputError::new(error.to_string()))?,
                        )
                        .map_err(|error| {
                            InputError::new(format!("Cannot create forwarding probe: {error}"))
                        })?,
                    );
                }
            }
        }
        drop(readers);
        if !forwarders.is_empty() {
            std::thread::sleep(FORWARDER_SETTLE_TIME);
            for forwarder in &mut forwarders {
                verify_output_ungrabbed(forwarder)
                    .map_err(|error| InputError::new(format!("Forwarding output: {error}")))?;
            }
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        let _transaction = lock(&self.capture_transaction);
        self.shared.running.store(false, Ordering::Release);
        self.shared.signal_physical_change();
        let threads = std::mem::take(&mut *lock(&self.reader_threads));
        for thread in threads {
            let _ = thread.join();
        }
        lock(&self.readers).clear();
        lock(&self.device_paths).clear();
        lock(&self.virtual_device).take();
        self.shared.key_states.clear();
        lock(&self.shared.held_counts).clear();
        self.shared
            .pending_binding_input
            .store(KeyCode::NONE.raw(), Ordering::Relaxed);
        self.initialized.store(false, Ordering::Release);
    }

    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn device_paths(&self) -> Vec<PathBuf> {
        lock(&self.device_paths).clone()
    }

    #[must_use]
    pub fn current_pressed_key(&self) -> Option<KeyCode> {
        (1..256)
            .map(KeyCode::new)
            .find(|key| self.shared.key_states.is_down(*key))
    }

    pub fn consume_next_transient_input(&self) -> Option<KeyCode> {
        let raw = self
            .shared
            .pending_binding_input
            .swap(KeyCode::NONE.raw(), Ordering::AcqRel);
        (raw != KeyCode::NONE.raw()).then_some(KeyCode::new(raw))
    }

    #[allow(clippy::significant_drop_tightening)] // uinput emit requires exclusive device access.
    fn emit(&self, events: &[InputEvent]) -> bool {
        let mut device = lock(&self.virtual_device);
        let Some(device) = device.as_mut() else {
            return false;
        };
        match device.emit(events) {
            Ok(()) => true,
            Err(error) => {
                crate::diagnostics::report_failure(format!(
                    "Linux input backend failed to write uinput events: {error}"
                ));
                false
            }
        }
    }
}

impl Drop for EvdevUinputInputDevice {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl KeyState for EvdevUinputInputDevice {
    fn is_pressed(&self, key: KeyCode) -> bool {
        self.shared.key_states.is_down(key)
    }

    fn capture_key(&self, owner: usize, key: KeyCode) -> Result<(), InputError> {
        let _transaction = lock(&self.capture_transaction);
        if !self.is_initialized() || self.shared.capture_faulted.load(Ordering::Acquire) {
            return Err(InputError::new(
                "Linux input capture is unavailable; restart SMU if an input device disconnected or forwarding failed",
            ));
        }
        if !capture_key_supported(key) || vk_to_evdev(key).is_none() {
            return Err(InputError::new(
                "key is not supported for physical capture on Linux",
            ));
        }
        if self.shared.key_states.owns_capture(owner, key) {
            return Ok(());
        }
        let readers = lock(&self.readers);
        let selected = readers
            .iter()
            .filter(|reader| lock(reader).supports_key(key))
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err(InputError::new(
                "no readable Linux keyboard can produce the requested key",
            ));
        }
        let keyd_present = selected
            .iter()
            .any(|reader| lock(reader).is_keyd_keyboard());
        // No input may be injected concurrently with this check. A grab here
        // is on SMU's own output only, never a user's physical input device.
        {
            let mut output_guard = lock(&self.virtual_device);
            let output = output_guard
                .as_mut()
                .ok_or_else(|| InputError::new("SMU output is unavailable"))?;
            verify_output_ungrabbed(output)
                .map_err(|error| output_capture_error(&error, keyd_present))?;
            drop(output_guard);
        }
        if self.shared.key_states.is_down(key) {
            return Err(InputError::retryable(
                "release the physical key before capture",
            ));
        }
        // Do not silently capture only some of the sources for this key.
        for (path, device) in evdev::enumerate() {
            if !is_own_virtual_device(&device)
                && device_supports_key(&device, key)
                && !selected.iter().any(|reader| lock(reader).path == path)
            {
                return Err(InputError::new(format!(
                    "keyboard {} is not monitored; restart SMU after changing input devices",
                    path.display()
                )));
            }
        }
        capture_readers(&self.shared, &selected, owner, key, keyd_present)?;
        self.shared.signal_physical_change();
        drop(readers);
        Ok(())
    }

    fn capture_is_active(&self, owner: usize, key: KeyCode) -> bool {
        self.is_initialized()
            && !self.shared.capture_faulted.load(Ordering::Acquire)
            && self.shared.key_states.owns_capture(owner, key)
    }

    fn release_captured_keys(&self, owner: usize) {
        let _transaction = lock(&self.capture_transaction);
        self.shared.key_states.release_owner(owner);
        self.shared.signal_physical_change();
    }

    fn current_pressed_key(&self) -> Option<KeyCode> {
        Self::current_pressed_key(self)
    }

    fn consume_next_transient_input(&self) -> Option<KeyCode> {
        Self::consume_next_transient_input(self)
    }

    fn input_change_sequence(&self) -> Option<u64> {
        self.is_initialized()
            .then(|| self.shared.changes.sequence())
    }

    fn wait_for_input_change(&self, since: u64, max_wait: Duration) {
        if self.is_initialized() {
            self.shared.wait_for_change(since, max_wait);
        } else {
            std::thread::sleep(max_wait.min(Duration::from_millis(2)));
        }
    }

    fn wake_input_waiters(&self) {
        self.shared.signal_physical_change();
    }
}

impl InputInjector for EvdevUinputInputDevice {
    fn hold_key(&self, key: KeyCode, _extended: bool) {
        let Some(evdev) = vk_to_evdev(key) else {
            return;
        };
        self.emit(&[InputEvent::new(EventType::KEY.0, evdev.0, 1)]);
    }

    fn release_key(&self, key: KeyCode, _extended: bool) {
        let Some(evdev) = vk_to_evdev(key) else {
            return;
        };
        self.emit(&[InputEvent::new(EventType::KEY.0, evdev.0, 0)]);
    }

    fn press_character(&self, character: u8, delay_ms: i32) -> bool {
        let Some(resolved) = resolve_character_with_x11(character) else {
            return false;
        };
        let mut down = resolved
            .modifier_evdev_keys
            .iter()
            .copied()
            .map(|key| InputEvent::new(EventType::KEY.0, key, 1))
            .collect::<Vec<_>>();
        down.push(InputEvent::new(EventType::KEY.0, resolved.evdev_key, 1));
        let pressed = self.emit(&down);
        std::thread::sleep(Duration::from_millis(
            u64::try_from(delay_ms.max(0)).unwrap_or_default(),
        ));

        let mut up = Vec::with_capacity(resolved.modifier_evdev_keys.len() + 1);
        up.push(InputEvent::new(EventType::KEY.0, resolved.evdev_key, 0));
        up.extend(
            resolved
                .modifier_evdev_keys
                .iter()
                .rev()
                .copied()
                .map(|key| InputEvent::new(EventType::KEY.0, key, 0)),
        );
        let released = self.emit(&up);
        pressed && released
    }

    fn move_mouse(&self, dx: i32, dy: i32) {
        self.emit(&[
            InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, dx),
            InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, dy),
        ]);
    }

    fn move_mouse_raw(&self, dx: i32, dy: i32) {
        self.move_mouse(dx, dy);
    }

    fn move_mouse_absolute(&self, x: i32, y: i32) -> Result<(), InputError> {
        if is_native_wayland_session() {
            let Some(portal) = &self.wayland_portal else {
                return Err(InputError::new(self.absolute_pointer_unavailable_reason()));
            };
            return portal
                .move_pointer_absolute(x, y)
                .map_err(|error| InputError::new(error.to_string()));
        }
        move_mouse_absolute_x11(x, y)
    }

    fn prefers_direct_absolute_positioning(&self) -> bool {
        is_native_wayland_session()
            && self
                .wayland_portal
                .as_ref()
                .is_some_and(|portal| portal.has_remote_desktop_control())
    }

    fn absolute_pointer_unavailable_reason(&self) -> String {
        linux_absolute_pointer_unavailable_reason(self.wayland_portal.as_deref())
    }

    fn mouse_wheel(&self, delta: i32) {
        let value = if delta >= 0 { 1 } else { -1 };
        self.emit(&[InputEvent::new(
            EventType::RELATIVE.0,
            RelativeAxisCode::REL_WHEEL.0,
            value,
        )]);
    }
}

fn resolve_character_with_x11(character: u8) -> Option<X11CharacterKey> {
    let (connection, _) = x11rb::connect(None).ok()?;
    let setup = connection.setup();
    let minimum_keycode = setup.min_keycode;
    let maximum_keycode = setup.max_keycode;
    let count = maximum_keycode
        .checked_sub(minimum_keycode)?
        .checked_add(1)?;
    let keyboard = connection
        .get_keyboard_mapping(minimum_keycode, count)
        .ok()?
        .reply()
        .ok()?;
    let modifiers = connection.get_modifier_mapping().ok()?.reply().ok()?;
    resolve_character_from_x11_maps(
        character,
        minimum_keycode,
        maximum_keycode,
        keyboard.keysyms_per_keycode,
        &keyboard.keysyms,
        &modifiers.keycodes,
    )
}

fn resolve_character_from_x11_maps(
    character: u8,
    minimum_keycode: u8,
    maximum_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: &[Keysym],
    modifier_keycodes: &[u8],
) -> Option<X11CharacterKey> {
    if keysyms_per_keycode == 0 || !modifier_keycodes.len().is_multiple_of(8) {
        return None;
    }
    let mod1_level3 = modifier_has_level3(
        3,
        modifier_keycodes,
        minimum_keycode,
        maximum_keycode,
        keysyms_per_keycode,
        keysyms,
    );
    let mod5_level3 = modifier_has_level3(
        7,
        modifier_keycodes,
        minimum_keycode,
        maximum_keycode,
        keysyms_per_keycode,
        keysyms,
    );

    for keycode in minimum_keycode..=maximum_keycode {
        let symbols = keysyms_for_keycode(
            keycode,
            minimum_keycode,
            maximum_keycode,
            keysyms_per_keycode,
            keysyms,
        );
        for state in X11_CANDIDATE_STATES {
            let symbol = keysym_for_state(symbols, state, mod1_level3, mod5_level3);
            if keysym_to_byte(symbol) != Some(character) || keycode < 8 {
                continue;
            }
            let evdev_key = u16::from(keycode) - 8;
            if evdev_key == 0 || evdev_key >= EVDEV_KEY_MAX_EXCLUSIVE {
                return None;
            }
            let modifier_evdev_keys = modifier_evdev_keys_for_state(state, modifier_keycodes)?;
            return Some(X11CharacterKey {
                evdev_key,
                modifier_evdev_keys,
            });
        }
    }
    None
}

fn keysyms_for_keycode(
    keycode: u8,
    minimum_keycode: u8,
    maximum_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: &[Keysym],
) -> &[Keysym] {
    if keycode < minimum_keycode || keycode > maximum_keycode || keysyms_per_keycode == 0 {
        return &[];
    }
    let width = usize::from(keysyms_per_keycode);
    let start = usize::from(keycode - minimum_keycode).saturating_mul(width);
    let end = start.saturating_add(width);
    keysyms.get(start..end).unwrap_or(&[])
}

fn modifier_has_level3(
    modifier_index: usize,
    modifier_keycodes: &[u8],
    minimum_keycode: u8,
    maximum_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: &[Keysym],
) -> bool {
    let per_modifier = modifier_keycodes.len() / 8;
    let start = modifier_index.saturating_mul(per_modifier);
    let end = start.saturating_add(per_modifier);
    modifier_keycodes.get(start..end).is_some_and(|keys| {
        keys.iter()
            .copied()
            .filter(|keycode| *keycode != 0)
            .any(|keycode| {
                keysyms_for_keycode(
                    keycode,
                    minimum_keycode,
                    maximum_keycode,
                    keysyms_per_keycode,
                    keysyms,
                )
                .iter()
                .any(|symbol| matches!(*symbol, XK_MODE_SWITCH | XK_ISO_LEVEL3_SHIFT))
            })
    })
}

fn keysym_for_state(symbols: &[Keysym], state: u8, mod1_level3: bool, mod5_level3: bool) -> Keysym {
    let shift = state & X11_SHIFT_MASK != 0;
    let level3 =
        (state & X11_MOD1_MASK != 0 && mod1_level3) || (state & X11_MOD5_MASK != 0 && mod5_level3);
    let mut pair = if level3 { 2 } else { 0 };
    if pair >= symbols.len()
        || (symbols.get(pair).copied().unwrap_or_default() == 0
            && symbols.get(pair + 1).copied().unwrap_or_default() == 0)
    {
        pair = 0;
    }
    let base = symbols.get(pair).copied().unwrap_or_default();
    let shifted = symbols.get(pair + 1).copied().unwrap_or_default();
    if shift {
        if shifted != 0 {
            shifted
        } else {
            ascii_upper_keysym(base)
        }
    } else if shifted == 0 {
        ascii_lower_keysym(base)
    } else {
        base
    }
}

const fn ascii_lower_keysym(symbol: Keysym) -> Keysym {
    if symbol >= b'A' as u32 && symbol <= b'Z' as u32 {
        symbol + 32
    } else {
        symbol
    }
}

const fn ascii_upper_keysym(symbol: Keysym) -> Keysym {
    if symbol >= b'a' as u32 && symbol <= b'z' as u32 {
        symbol - 32
    } else {
        symbol
    }
}

fn keysym_to_byte(symbol: Keysym) -> Option<u8> {
    u8::try_from(symbol).ok()
}

fn modifier_evdev_keys_for_state(state: u8, modifier_keycodes: &[u8]) -> Option<Vec<u16>> {
    let per_modifier = modifier_keycodes.len() / 8;
    let mut result = Vec::new();
    for modifier_index in 0..8 {
        if state & (1 << modifier_index) == 0 {
            continue;
        }
        let start = modifier_index * per_modifier;
        let end = start + per_modifier;
        let modifier_keycode = modifier_keycodes
            .get(start..end)?
            .iter()
            .copied()
            .find(|keycode| *keycode >= 8)?;
        let evdev_key = u16::from(modifier_keycode) - 8;
        if evdev_key == 0 || evdev_key >= EVDEV_KEY_MAX_EXCLUSIVE {
            return None;
        }
        result.push(evdev_key);
    }
    Some(result)
}

fn create_virtual_device() -> std::io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<EvKeyCode>::new();
    for code in 0..EVDEV_KEY_MAX_EXCLUSIVE {
        keys.insert(EvKeyCode::new(code));
    }
    let axes = AttributeSet::from_iter([
        RelativeAxisCode::REL_X,
        RelativeAxisCode::REL_Y,
        RelativeAxisCode::REL_WHEEL,
    ]);
    VirtualDevice::builder()?
        .name(DEVICE_NAME)
        .input_id(InputId::new(
            BusType::BUS_USB,
            SMU_VENDOR,
            SMU_OUTPUT_PRODUCT,
            1,
        ))
        .with_keys(&keys)?
        .with_relative_axes(&axes)?
        .build()
}

fn is_keyd_keyboard(device: &Device) -> bool {
    let id = device.input_id();
    id.vendor() == KEYD_VENDOR
        && id.product() == KEYD_KEYBOARD_PRODUCT
        && device.name() == Some("keyd virtual keyboard")
}

/// Test ownership of a newly created SMU output. No input is emitted.
/// A remapper owning this device would make its input indistinguishable from
/// physical input at the downstream reader. Never probe a hardware device here.
fn verify_output_ungrabbed(output: &mut VirtualDevice) -> io::Result<()> {
    let mut nodes = output.enumerate_dev_nodes_blocking()?;
    let path = nodes.next().transpose()?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "SMU virtual event node is not ready",
        )
    })?;
    let mut device = Device::open(path)?;
    if device.get_key_state()?.iter().next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "SMU output has a held key",
        ));
    }
    device.grab()?;
    device.ungrab()
}

fn output_capture_error(error: &io::Error, keyd_present: bool) -> InputError {
    if error.raw_os_error() == Some(libc::EBUSY) && keyd_present {
        crate::diagnostics::report_keyd_capture_conflict();
        return InputError::new(
            "SMU output is exclusively grabbed while keyd is active; complete the keyd compatibility setup and run the macro again",
        );
    }
    let message = format!("SMU cannot verify independent synthetic or forwarding input: {error}");
    if error.kind() == io::ErrorKind::WouldBlock {
        InputError::retryable(message)
    } else {
        InputError::new(message)
    }
}

fn is_own_virtual_device(device: &Device) -> bool {
    matches!(device.name(), Some(DEVICE_NAME | FORWARDER_NAME))
}

fn looks_like_keyboard(device: &Device) -> bool {
    !is_own_virtual_device(device)
        && device.supported_keys().is_some_and(|keys| {
            [
                EvKeyCode::KEY_A,
                EvKeyCode::KEY_SPACE,
                EvKeyCode::KEY_ENTER,
                EvKeyCode::KEY_ESC,
            ]
            .into_iter()
            .any(|key| keys.contains(key))
        })
}

fn looks_like_mouse(device: &Device) -> bool {
    !is_own_virtual_device(device)
        && device.supported_relative_axes().is_some_and(|axes| {
            [RelativeAxisCode::REL_X, RelativeAxisCode::REL_Y]
                .into_iter()
                .any(|axis| axes.contains(axis))
        })
        && device.supported_keys().is_some_and(|keys| {
            [
                EvKeyCode::BTN_LEFT,
                EvKeyCode::BTN_RIGHT,
                EvKeyCode::BTN_MIDDLE,
            ]
            .into_iter()
            .any(|key| keys.contains(key))
        })
}

fn detect_input_devices() -> Result<Vec<PathBuf>, InputError> {
    let mut devices = evdev::enumerate().collect::<Vec<_>>();
    devices.sort_by(|left, right| left.0.cmp(&right.0));
    let mut paths = BTreeSet::new();
    let mut has_keyboard = false;
    let mut has_mouse = false;
    for (path, device) in &devices {
        let keyboard = looks_like_keyboard(device);
        let mouse = looks_like_mouse(device);
        if keyboard || mouse {
            paths.insert(path.clone());
        }
        has_keyboard |= keyboard;
        has_mouse |= mouse;
    }

    if !has_keyboard || !has_mouse {
        append_interactive_detection(&mut paths, &mut devices, &mut has_keyboard, &mut has_mouse)?;
    }
    if paths.is_empty() {
        return Err(InputError::new(
            "Linux input backend did not find readable /dev/input/event* keyboard or mouse devices.",
        ));
    }
    Ok(paths.into_iter().collect())
}

fn append_interactive_detection(
    paths: &mut BTreeSet<PathBuf>,
    devices: &mut [(PathBuf, Device)],
    has_keyboard: &mut bool,
    has_mouse: &mut bool,
) -> Result<(), InputError> {
    for (_, device) in devices.iter() {
        let _ = device.set_nonblocking(true);
    }
    let deadline = Instant::now() + INTERACTIVE_DETECTION_TIMEOUT;
    while (!*has_keyboard || !*has_mouse) && Instant::now() < deadline {
        for (path, device) in devices.iter_mut() {
            if is_own_virtual_device(device) {
                continue;
            }
            match device.fetch_events() {
                Ok(events) => {
                    for event in events {
                        let (keyboard, mouse) = classify_interactive_event(&event);
                        if keyboard && !*has_keyboard {
                            paths.insert(path.clone());
                            *has_keyboard = true;
                        }
                        if mouse && !*has_mouse {
                            paths.insert(path.clone());
                            *has_mouse = true;
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {}
            }
        }
        if !*has_keyboard || !*has_mouse {
            std::thread::sleep(INTERACTIVE_POLL_INTERVAL);
        }
    }
    if !*has_keyboard || !*has_mouse {
        return Err(InputError::new(
            "Linux input backend could not detect both keyboard and mouse event devices.",
        ));
    }
    Ok(())
}

fn classify_interactive_event(event: &InputEvent) -> (bool, bool) {
    let keyboard = event.event_type() == EventType::KEY
        && event.value() == 1
        && event.code() < EvKeyCode::BTN_LEFT.0;
    let mouse_relative = event.event_type() == EventType::RELATIVE
        && matches!(
            event.code(),
            code if code == RelativeAxisCode::REL_X.0
                || code == RelativeAxisCode::REL_Y.0
                || code == RelativeAxisCode::REL_WHEEL.0
        );
    let mouse_key = event.event_type() == EventType::KEY
        && (EvKeyCode::BTN_LEFT.0..=EvKeyCode::BTN_TASK.0).contains(&event.code());
    (keyboard, mouse_relative || mouse_key)
}

// Use readiness notification rather than waking every 50 ms to discover that nothing
// happened. This also processes physical hotkeys immediately on kernel notification.
// The bounded poll timeout retains the existing 50 ms shutdown/join bound.
fn wait_for_evdev_readable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: descriptor is a valid writable pollfd and libc::poll never retains the pointer.
    let ready = unsafe { libc::poll(&raw mut descriptor, 1, millis) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    if descriptor.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "evdev device disconnected",
        ));
    }
    Ok(ready > 0 && descriptor.revents & libc::POLLIN != 0)
}

// The existing backend discovers physical devices at startup. A newly attached
// keyboard cannot safely join a live exclusive capture without a topology
// transaction; invalidate rather than silently let a second source leak.
fn monitor_capture_topology(shared: &SharedInputState, known_paths: &BTreeSet<PathBuf>) {
    let mut previous_paths = BTreeSet::new();
    let mut previous_keys = Vec::new();
    while shared.running.load(Ordering::Acquire) {
        let sequence = shared.changes.sequence();
        let keys = shared.key_states.captured_keys();
        if keys.is_empty() || shared.capture_faulted.load(Ordering::Acquire) {
            previous_paths.clear();
            previous_keys.clear();
            shared.wait_for_change(sequence, Duration::from_secs(1));
            continue;
        }
        let paths = std::fs::read_dir("/dev/input")
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("event"))
            })
            .collect::<BTreeSet<_>>();
        if paths == previous_paths && keys == previous_keys {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        previous_paths = paths;
        previous_keys.clone_from(&keys);
        for path in previous_paths.difference(known_paths) {
            let Ok(device) = Device::open(path) else {
                // udev may not have applied access permissions yet. Retry the scan.
                previous_keys.clear();
                continue;
            };
            if !is_own_virtual_device(&device)
                && keys.iter().any(|key| device_supports_key(&device, *key))
            {
                shared.capture_faulted.store(true, Ordering::Release);
                shared.key_states.invalidate_captures();
                shared.signal_physical_change();
                crate::diagnostics::report_failure(format!(
                    "new keyboard {} appeared during input capture; restart SMU",
                    path.display()
                ));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn device_supports_key(device: &Device, key: KeyCode) -> bool {
    device
        .supported_keys()
        .is_some_and(|keys| keys.iter().any(|raw| evdev_to_vk(raw.0) == key))
}

fn create_forwarder(device: &Device) -> io::Result<VirtualDevice> {
    // Only clone devices whose input event types we can actually forward.
    // LEDs and repeat configuration are output/control events, not key input.
    if device.supported_events().iter().any(|kind| {
        !matches!(
            kind,
            EventType::SYNCHRONIZATION
                | EventType::KEY
                | EventType::RELATIVE
                | EventType::ABSOLUTE
                | EventType::MISC
                | EventType::SWITCH
                | EventType::LED
                | EventType::REPEAT
        )
    }) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "keyboard has unsupported event capabilities",
        ));
    }
    let keys = device
        .supported_keys()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "device has no keys"))?;
    let mut builder = VirtualDevice::builder()?
        .name(FORWARDER_NAME)
        .input_id(InputId::new(
            BusType::BUS_USB,
            SMU_VENDOR,
            SMU_FORWARDER_PRODUCT,
            1,
        ))
        .with_keys(keys)?
        .with_properties(device.properties())?;
    if let Some(axes) = device.supported_relative_axes() {
        builder = builder.with_relative_axes(axes)?;
    }
    if device.supported_absolute_axes().is_some() {
        for (axis, info) in device.get_absinfo()? {
            builder = builder.with_absolute_axis(&UinputAbsSetup::new(axis, info))?;
        }
    }
    if let Some(switches) = device.supported_switches() {
        builder = builder.with_switches(switches)?;
    }
    if let Some(misc) = device.misc_properties() {
        builder = builder.with_msc(misc)?;
    }
    builder.build()
}

struct ReaderDevice {
    path: PathBuf,
    device: Option<Device>,
    held: BTreeSet<u16>,
    connected: bool,
    grabbed: bool,
    upstream_busy: bool,
    forwarder: Option<VirtualDevice>,
    pending: Vec<InputEvent>,
}

impl ReaderDevice {
    fn open(path: PathBuf) -> io::Result<Self> {
        let device = Device::open(&path)?;
        device.set_nonblocking(true)?;
        Ok(Self {
            path,
            device: Some(device),
            held: BTreeSet::new(),
            connected: true,
            grabbed: false,
            upstream_busy: false,
            forwarder: None,
            pending: Vec::new(),
        })
    }

    fn device(&self) -> io::Result<&Device> {
        self.device
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "keyboard disconnected"))
    }

    fn device_mut(&mut self) -> io::Result<&mut Device> {
        self.device
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "keyboard disconnected"))
    }

    fn is_keyd_keyboard(&self) -> bool {
        self.device().is_ok_and(is_keyd_keyboard)
    }

    fn supports_key(&self, key: KeyCode) -> bool {
        self.connected
            && self
                .device()
                .is_ok_and(|device| device_supports_key(device, key))
    }

    fn seed_physical_state(&mut self, shared: &SharedInputState) {
        if let Ok(keys) = self.device().and_then(Device::get_key_state) {
            for key in &keys {
                self.held.insert(key.0);
                update_device_key(shared, key.0, true, true);
            }
        }
    }

    fn grab_idle(&mut self) -> io::Result<()> {
        self.device_mut()?.grab()?;
        self.grabbed = true;
        // Check again after the exclusive grab, closing the normal pre-grab race.
        match self.device().and_then(Device::get_key_state) {
            Ok(keys) if keys.iter().next().is_none() => Ok(()),
            result => {
                self.stop_forwarding();
                Err(result.err().unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "a key was pressed while starting capture",
                    )
                }))
            }
        }
    }

    fn stop_forwarding(&mut self) {
        if self.grabbed {
            if let Err(error) = self.device_mut().and_then(Device::ungrab) {
                crate::diagnostics::report_failure(format!(
                    "cannot release Linux keyboard grab {}: {error}",
                    self.path.display()
                ));
                // Closing the file descriptor releases EVIOCGRAB even if the ioctl fails.
                self.device.take();
                self.connected = false;
            }
            self.grabbed = false;
        }
        self.pending.clear();
        self.forwarder.take();
    }

    fn read_pending(&mut self, shared: &SharedInputState) -> io::Result<()> {
        let events = match self.device_mut()?.fetch_events() {
            Ok(events) => events.collect::<Vec<_>>(),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        };
        for event in events {
            self.process_event(shared, event)?;
        }
        Ok(())
    }

    fn process_event(&mut self, shared: &SharedInputState, event: InputEvent) -> io::Result<()> {
        let kind = event.event_type();
        let mut suppressed = false;
        if kind == EventType::KEY {
            if self.upstream_busy {
                // An exclusively grabbed upstream source should not deliver
                // keys here. Its owner released it or changed topology.
                self.upstream_busy = false;
                if shared.key_states.has_captures() {
                    shared.capture_faulted.store(true, Ordering::Release);
                    shared.key_states.invalidate_captures();
                    shared.signal_physical_change();
                    crate::diagnostics::report_failure(format!(
                        "previously intercepted keyboard {} resumed direct input; capture invalidated",
                        self.path.display()
                    ));
                }
            }
            let down = event.value() != 0;
            let changed = if down {
                self.held.insert(event.code())
            } else {
                self.held.remove(&event.code())
            };
            suppressed = update_device_key(shared, event.code(), down, changed);
        } else if kind == EventType::RELATIVE
            && event.code() == RelativeAxisCode::REL_WHEEL.0
            && event.value() != 0
        {
            shared.pending_binding_input.store(
                if event.value() > 0 {
                    KeyCode::MOUSE_WHEEL_UP.raw()
                } else {
                    KeyCode::MOUSE_WHEEL_DOWN.raw()
                },
                Ordering::Release,
            );
            shared.signal_physical_change();
        }
        if !self.grabbed {
            return Ok(());
        }
        if kind == EventType::SYNCHRONIZATION && event.code() == SynchronizationCode::SYN_REPORT.0 {
            if !self.pending.is_empty() {
                let forwarder = self
                    .forwarder
                    .as_mut()
                    .ok_or_else(|| io::Error::other("keyboard forwarding device missing"))?;
                forwarder.emit(&self.pending)?;
                self.pending.clear();
            }
        } else if suppressed {
            // MSC_SCAN immediately before a captured EV_KEY belongs to that key.
            while self
                .pending
                .last()
                .is_some_and(|event| event.event_type() == EventType::MISC)
            {
                self.pending.pop();
            }
        } else if !matches!(
            kind,
            EventType::LED | EventType::REPEAT | EventType::SYNCHRONIZATION
        ) {
            self.pending.push(event);
        }
        Ok(())
    }

    fn disconnect(&mut self, shared: &SharedInputState) {
        let was_grabbed = self.grabbed;
        self.stop_forwarding();
        self.connected = false;
        self.device.take();
        for key in std::mem::take(&mut self.held) {
            update_device_key(shared, key, false, true);
        }
        if shared.running.load(Ordering::Acquire)
            && (was_grabbed || shared.key_states.has_captures())
        {
            shared.capture_faulted.store(true, Ordering::Release);
            shared.key_states.invalidate_captures();
            crate::diagnostics::report_failure(format!(
                "Linux keyboard {} disconnected or failed forwarding; active capture leases were invalidated",
                self.path.display()
            ));
        }
    }
}

/// Acquire only actual delivery sources. A busy raw source can be upstream
/// of keyd; accept that only after keyd's real downstream keyboard was grabbed.
/// Every other reachable keyboard is still captured, including devices excluded
/// from keyd. A later event from a skipped source invalidates the leases.
#[allow(clippy::too_many_lines)]
fn capture_readers(
    shared: &SharedInputState,
    selected: &[&Arc<Mutex<ReaderDevice>>],
    owner: usize,
    key: KeyCode,
    keyd_present: bool,
) -> Result<(), InputError> {
    let mut created = false;
    for reader in selected {
        let mut reader = lock(reader);
        if reader.forwarder.is_none() {
            reader.forwarder = Some(
                create_forwarder(
                    reader
                        .device()
                        .map_err(|error| InputError::new(error.to_string()))?,
                )
                .map_err(|error| {
                    InputError::new(format!(
                        "cannot create keyboard forwarder for {}: {error}",
                        reader.path.display()
                    ))
                })?,
            );
            created = true;
        }
        drop(reader);
    }
    if created {
        std::thread::sleep(FORWARDER_SETTLE_TIME);
    }
    let mut guards = selected
        .iter()
        .map(|reader| lock(reader))
        .collect::<Vec<_>>();
    // Capture keyd first, so an EBUSY on a raw device is only accepted
    // with its known downstream route already secured.
    guards.sort_by_key(|reader| !reader.is_keyd_keyboard());
    for reader in &mut guards {
        if !reader.grabbed {
            let forwarder = reader
                .forwarder
                .as_mut()
                .ok_or_else(|| InputError::new("missing keyboard forwarder"))?;
            verify_output_ungrabbed(forwarder)
                .map_err(|error| output_capture_error(&error, keyd_present))?;
        }
    }
    let mut acquired = Vec::new();
    let mut downstream_grabbed = false;
    let result = (|| {
        for (index, reader) in guards.iter_mut().enumerate() {
            if !reader.connected {
                return Err(InputError::new("a required keyboard disconnected"));
            }
            if reader.grabbed {
                downstream_grabbed |= reader.is_keyd_keyboard();
                continue;
            }
            // Consume queued passive events before changing delivery paths.
            reader.read_pending(shared).map_err(|error| {
                InputError::new(format!("cannot read keyboard before capture: {error}"))
            })?;
            // An upstream device may be held even though its events are routed
            // elsewhere; do not reject it before discovering grab ownership.
            // Check idle before attempting a grab on any directly reachable device.
            let held = reader
                .device()
                .and_then(Device::get_key_state)
                .map_err(|error| InputError::new(error.to_string()))?
                .iter()
                .next()
                .is_some();
            if held {
                return Err(InputError::retryable(
                    "release all keys on the affected keyboards before capture",
                ));
            }
            match reader.grab_idle() {
                Ok(()) => {
                    acquired.push(index);
                    reader.upstream_busy = false;
                    downstream_grabbed |= reader.is_keyd_keyboard();
                }
                Err(error)
                    if error.raw_os_error() == Some(libc::EBUSY)
                        && keyd_present
                        && downstream_grabbed
                        && !reader.is_keyd_keyboard() =>
                {
                    reader.upstream_busy = true;
                    reader.forwarder.take();
                    // Remove any stale seed from a previously grabbed upstream source.
                    for raw in std::mem::take(&mut reader.held) {
                        update_device_key(shared, raw, false, true);
                    }
                }
                Err(error) => {
                    let message = format!(
                        "cannot exclusively capture keyboard {}: {error}",
                        reader.path.display()
                    );
                    return Err(if error.kind() == io::ErrorKind::WouldBlock {
                        InputError::retryable(message)
                    } else {
                        InputError::new(message)
                    });
                }
            }
        }
        if shared.capture_faulted.load(Ordering::Acquire) {
            return Err(InputError::new(
                "Linux capture failed while a device disconnected",
            ));
        }
        shared.key_states.acquire(owner, key)
    })();
    if result.is_err() {
        for index in acquired {
            // No lease was installed. Forward queued input normally and let
            // the reader drain before ungrabbing, including any racing press.
            let reader = &mut guards[index];
            if reader.read_pending(shared).is_ok()
                && reader.held.is_empty()
                && reader.pending.is_empty()
                && reader
                    .device()
                    .and_then(Device::get_key_state)
                    .is_ok_and(|keys| keys.iter().next().is_none())
            {
                reader.stop_forwarding();
            }
        }
    }
    drop(guards);
    result
}

fn reader_thread(shared: &SharedInputState, reader: &Mutex<ReaderDevice>) {
    let Ok(fd) = lock(reader).device().map(AsRawFd::as_raw_fd) else {
        return;
    };
    while shared.running.load(Ordering::Acquire) {
        let readable = match wait_for_evdev_readable(fd, READER_POLL_INTERVAL) {
            Ok(readable) => readable,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut reader = lock(reader);
        if !reader.connected {
            break;
        }
        if readable && reader.read_pending(shared).is_err() {
            break;
        }
        // Drain an in-flight physical press and all forwarded key presses
        // before handing the original device back to the compositor.
        if reader.grabbed
            && !shared
                .key_states
                .captured_keys()
                .iter()
                .any(|key| reader.supports_key(*key))
            && reader.held.is_empty()
            && reader.pending.is_empty()
            && reader
                .device()
                .and_then(Device::get_key_state)
                .is_ok_and(|keys| keys.iter().next().is_none())
        {
            reader.stop_forwarding();
        }
    }
    let mut reader = lock(reader);
    reader.disconnect(shared);
}

fn update_device_key(
    shared: &SharedInputState,
    evdev_code: u16,
    down: bool,
    changed: bool,
) -> bool {
    let key = evdev_to_vk(evdev_code);
    let mut counts = lock(&shared.held_counts);
    if changed {
        if down {
            *counts.entry(key).or_default() += 1;
        } else if let Some(count) = counts.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&key);
            }
        }
    }
    let aggregate = counts.contains_key(&key);
    let previous = shared.key_states.is_down(key);
    let suppressed = shared.key_states.observe(key, aggregate);
    if previous != aggregate {
        shared.signal_physical_change();
    }
    // Keep aggregate count and published key state ordered across readers.
    drop(counts);
    suppressed
}

#[cfg(test)]
fn set_key_state_from_evdev(shared: &SharedInputState, evdev_code: u16, pressed: bool) {
    let previous = shared.key_states.is_down(evdev_to_vk(evdev_code));
    update_device_key(shared, evdev_code, pressed, previous != pressed);
}

#[must_use]
#[allow(clippy::too_many_lines, clippy::match_same_arms)]
pub const fn vk_to_evdev(key: KeyCode) -> Option<EvKeyCode> {
    let raw = key.raw();
    let code = match raw {
        0xA0 | 0x10 => 42,
        0xA1 => 54,
        0xA2 | 0x11 => 29,
        0xA3 => 97,
        0xA4 | 0x12 => 56,
        0xA5 => 100,
        0x01 => 0x110,
        0x02 => 0x111,
        0x04 => 0x112,
        0x05 => 0x113,
        0x06 => 0x114,
        0x1B => 1,
        0x31 => 2,
        0x32 => 3,
        0x33 => 4,
        0x34 => 5,
        0x35 => 6,
        0x36 => 7,
        0x37 => 8,
        0x38 => 9,
        0x39 => 10,
        0x30 => 11,
        0xBD => 12,
        0xBB => 13,
        0x08 => 14,
        0x09 => 15,
        0x51 => 16,
        0x57 => 17,
        0x45 => 18,
        0x52 => 19,
        0x54 => 20,
        0x59 => 21,
        0x55 => 22,
        0x49 => 23,
        0x4F => 24,
        0x50 => 25,
        0xDB => 26,
        0xDD => 27,
        0x0D => 28,
        0x41 => 30,
        0x53 => 31,
        0x44 => 32,
        0x46 => 33,
        0x47 => 34,
        0x48 => 35,
        0x4A => 36,
        0x4B => 37,
        0x4C => 38,
        0xBA => 39,
        0xDE => 40,
        0xC0 => 41,
        0xDC => 43,
        0x5A => 44,
        0x58 => 45,
        0x43 => 46,
        0x56 => 47,
        0x42 => 48,
        0x4E => 49,
        0x4D => 50,
        0xBC => 51,
        0xBE => 52,
        0xBF => 53,
        0x6A => 55,
        0x20 => 57,
        0x14 => 58,
        0x70 => 59,
        0x71 => 60,
        0x72 => 61,
        0x73 => 62,
        0x74 => 63,
        0x75 => 64,
        0x76 => 65,
        0x77 => 66,
        0x78 => 67,
        0x79 => 68,
        0x90 => 69,
        0x91 => 70,
        0x67 => 71,
        0x68 => 72,
        0x69 => 73,
        0x6D => 74,
        0x64 => 75,
        0x65 => 76,
        0x66 => 77,
        0x6B => 78,
        0x61 => 79,
        0x62 => 80,
        0x63 => 81,
        0x60 => 82,
        0x6E => 83,
        0x7A => 87,
        0x7B => 88,
        0x6F => 98,
        0x2C => 99,
        0x24 => 102,
        0x26 => 103,
        0x21 => 104,
        0x25 => 105,
        0x27 => 106,
        0x23 => 107,
        0x28 => 108,
        0x22 => 109,
        0x2D => 110,
        0x2E => 111,
        0x13 => 119,
        0x5B => 125,
        0x5C => 126,
        0x5D => 127,
        0x7C => 183,
        0x7D => 184,
        0x7E => 185,
        0x7F => 186,
        0x80 => 187,
        0x81 => 188,
        0x82 => 189,
        0x83 => 190,
        0x84 => 191,
        0x85 => 192,
        0x86 => 193,
        0x87 => 194,
        _ => return None,
    };
    Some(EvKeyCode::new(code))
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub const fn evdev_to_vk(evdev_code: u16) -> KeyCode {
    let raw = match evdev_code {
        0x110 => 0x01,
        0x111 => 0x02,
        0x112 => 0x04,
        0x113 => 0x05,
        0x114 => 0x06,
        1 => 0x1B,
        2 => 0x31,
        3 => 0x32,
        4 => 0x33,
        5 => 0x34,
        6 => 0x35,
        7 => 0x36,
        8 => 0x37,
        9 => 0x38,
        10 => 0x39,
        11 => 0x30,
        12 => 0xBD,
        13 => 0xBB,
        14 => 0x08,
        15 => 0x09,
        16 => 0x51,
        17 => 0x57,
        18 => 0x45,
        19 => 0x52,
        20 => 0x54,
        21 => 0x59,
        22 => 0x55,
        23 => 0x49,
        24 => 0x4F,
        25 => 0x50,
        26 => 0xDB,
        27 => 0xDD,
        28 | 96 => 0x0D,
        29 | 97 => 0x11,
        30 => 0x41,
        31 => 0x53,
        32 => 0x44,
        33 => 0x46,
        34 => 0x47,
        35 => 0x48,
        36 => 0x4A,
        37 => 0x4B,
        38 => 0x4C,
        39 => 0xBA,
        40 => 0xDE,
        41 => 0xC0,
        42 | 54 => 0x10,
        43 => 0xDC,
        44 => 0x5A,
        45 => 0x58,
        46 => 0x43,
        47 => 0x56,
        48 => 0x42,
        49 => 0x4E,
        50 => 0x4D,
        51 => 0xBC,
        52 => 0xBE,
        53 => 0xBF,
        55 => 0x6A,
        56 | 100 => 0x12,
        57 => 0x20,
        58 => 0x14,
        59 => 0x70,
        60 => 0x71,
        61 => 0x72,
        62 => 0x73,
        63 => 0x74,
        64 => 0x75,
        65 => 0x76,
        66 => 0x77,
        67 => 0x78,
        68 => 0x79,
        69 => 0x90,
        70 => 0x91,
        71 => 0x67,
        72 => 0x68,
        73 => 0x69,
        74 => 0x6D,
        75 => 0x64,
        76 => 0x65,
        77 => 0x66,
        78 => 0x6B,
        79 => 0x61,
        80 => 0x62,
        81 => 0x63,
        82 => 0x60,
        83 => 0x6E,
        87 => 0x7A,
        88 => 0x7B,
        98 => 0x6F,
        99 => 0x2C,
        102 => 0x24,
        103 => 0x26,
        104 => 0x21,
        105 => 0x25,
        106 => 0x27,
        107 => 0x23,
        108 => 0x28,
        109 => 0x22,
        110 => 0x2D,
        111 => 0x2E,
        119 => 0x13,
        125 => 0x5B,
        126 => 0x5C,
        127 => 0x5D,
        183 => 0x7C,
        184 => 0x7D,
        185 => 0x7E,
        186 => 0x7F,
        187 => 0x80,
        188 => 0x81,
        189 => 0x82,
        190 => 0x83,
        191 => 0x84,
        192 => 0x85,
        193 => 0x86,
        194 => 0x87,
        _ => 0x0F,
    };
    KeyCode::new(raw)
}

fn is_native_wayland_session() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value.eq_ignore_ascii_case("wayland"))
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn move_mouse_absolute_x11(x: i32, y: i32) -> Result<(), InputError> {
    let (connection, screen_index) = x11rb::connect(None)
        .map_err(|_| InputError::new(linux_absolute_pointer_unavailable_reason(None)))?;
    let screen = connection
        .setup()
        .roots
        .get(screen_index)
        .ok_or_else(|| InputError::new(linux_absolute_pointer_unavailable_reason(None)))?;
    let width = i32::from(screen.width_in_pixels);
    let height = i32::from(screen.height_in_pixels);
    if width <= 0 || height <= 0 {
        return Err(InputError::new(
            "absolute screen coordinates are unavailable. X11 reported invalid screen bounds.",
        ));
    }
    let x = x.clamp(0, width - 1);
    let y = y.clamp(0, height - 1);
    let x = i16::try_from(x).unwrap_or(i16::MAX);
    let y = i16::try_from(y).unwrap_or(i16::MAX);
    let cookie = connection
        .warp_pointer(x11rb::NONE, screen.root, 0, 0, 0, 0, x, y)
        .map_err(|_| InputError::new("absolute X11 cursor movement failed"))?;
    cookie
        .check()
        .map_err(|_| InputError::new("absolute X11 cursor movement failed"))?;
    connection
        .flush()
        .map_err(|_| InputError::new("absolute X11 cursor movement failed"))?;
    Ok(())
}

fn linux_absolute_pointer_unavailable_reason(portal: Option<&WaylandPortalCapture>) -> String {
    if is_native_wayland_session() {
        if let Some(portal) = portal {
            if portal.has_remote_desktop_control() {
                return "Wayland RemoteDesktop lets moveMouseAbs target the selected monitor, but does not reveal the current global cursor position. Relative operations that need that position, including moveMouse in absolute mode and moveDegrees in absolute mode, remain unavailable."
                    .to_owned();
            }
            if !portal.is_active() {
                return "absolute screen coordinates are unavailable on native Wayland. moveMouseAbs cannot use a global cursor position; to use getPixelColor or getPixelRect, open Settings and choose Enable Wayland Screen Capture."
                    .to_owned();
            }
            return "absolute mouse positioning is unavailable on native Wayland. The active ScreenCast monitor will become available to pixel APIs after PipeWire delivers its first frame."
                .to_owned();
        }
        return "absolute screen coordinates are unavailable on native Wayland. moveMouseAbs requires a composed Wayland RemoteDesktop portal service."
            .to_owned();
    }
    let display = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
    if !display {
        return "absolute screen coordinates are unavailable. moveMouseAbs and getPixelColor on Linux currently require an X11 DISPLAY so SMU can query the global cursor position and active monitor bounds."
            .to_owned();
    }
    if x11rb::connect(None).is_err() {
        return "absolute screen coordinates are unavailable. moveMouseAbs and getPixelColor on Linux require X11 cursor-position access, but XOpenDisplay failed for the current DISPLAY."
            .to_owned();
    }
    "absolute screen coordinates are unavailable. moveMouseAbs and getPixelColor on Linux require X11 cursor-position and active-monitor queries, but the current X11 query failed."
        .to_owned()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    #[test]
    fn keyd_dialog_requires_busy_output_and_active_keyd() {
        let _ = crate::diagnostics::take_keyd_capture_conflict();
        for (errno, keyd, expected) in [
            (libc::EBUSY, false, false),
            (libc::EACCES, true, false),
            (libc::EAGAIN, true, false),
            (libc::EBUSY, true, true),
        ] {
            let _ = output_capture_error(&io::Error::from_raw_os_error(errno), keyd);
            assert_eq!(crate::diagnostics::take_keyd_capture_conflict(), expected);
        }
        assert!(!crate::diagnostics::take_keyd_capture_conflict());
    }

    #[test]
    fn simultaneous_physical_keys_across_devices_do_not_clear_early() {
        let shared = SharedInputState::default();
        let key = KeyCode::new(0x45);
        shared.key_states.acquire(1, key).expect("capture");
        assert!(update_device_key(&shared, EvKeyCode::KEY_E.0, true, true));
        assert!(update_device_key(&shared, EvKeyCode::KEY_E.0, true, true));
        assert!(update_device_key(&shared, EvKeyCode::KEY_E.0, true, false)); // autorepeat
        assert!(update_device_key(&shared, EvKeyCode::KEY_E.0, false, true));
        assert!(shared.key_states.is_down(key));
        shared.key_states.release_owner(1);
        assert!(update_device_key(&shared, EvKeyCode::KEY_E.0, false, true));
        assert!(!shared.key_states.is_down(key));
        assert!(!shared.key_states.has_captures());
    }

    fn test_virtual_node(device: &mut VirtualDevice, expected_name: &str) -> PathBuf {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(nodes) = device.enumerate_dev_nodes_blocking() {
                for path in nodes.flatten() {
                    if Device::open(&path).is_ok_and(|device| device.name() == Some(expected_name))
                    {
                        return path;
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "uinput event node did not become readable"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn test_observer(path: &Path) -> Device {
        let device = Device::open(path).expect("open test device observer");
        device
            .set_nonblocking(true)
            .expect("nonblocking test device");
        device
    }

    #[allow(clippy::panic)] // Unexpected kernel I/O errors must fail this isolated test.
    fn read_test_key_events(device: &mut Device) -> Vec<(u16, i32)> {
        match device.fetch_events() {
            Ok(events) => events
                .filter(|event| event.event_type() == EventType::KEY)
                .map(|event| (event.code(), event.value()))
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Vec::new(),
            Err(error) => panic!("read isolated input events: {error}"),
        }
    }

    #[test]
    #[ignore = "requires Linux evdev/uinput access; only isolated virtual devices are grabbed"]
    #[allow(clippy::too_many_lines)]
    fn native_same_key_capture_separates_hardware_and_injection() {
        let backend = EvdevUinputInputDevice::new();
        let keys = AttributeSet::from_iter([EvKeyCode::KEY_E, EvKeyCode::KEY_A]);
        let mut physical = VirtualDevice::builder()
            .expect("uinput")
            .name("SMU isolated capture test source")
            .with_keys(&keys)
            .expect("keys")
            .build()
            .expect("physical source");
        let physical_path = test_virtual_node(&mut physical, "SMU isolated capture test source");
        let mut reader = ReaderDevice::open(physical_path.clone()).expect("reader");
        let mut original_observer = test_observer(&physical_path);
        let mut forwarder =
            create_forwarder(reader.device().expect("physical device")).expect("forwarder");
        let forward_path = test_virtual_node(&mut forwarder, FORWARDER_NAME);
        let mut delivered = test_observer(&forward_path);
        delivered
            .grab()
            .expect("isolate delivered events from the user's desktop");
        reader.forwarder = Some(forwarder);
        let mut output = VirtualDevice::builder()
            .expect("uinput")
            .name("SMU isolated capture test output")
            .with_keys(&keys)
            .expect("keys")
            .build()
            .expect("synthetic output");
        let output_path = test_virtual_node(&mut output, "SMU isolated capture test output");
        let mut synthetic = test_observer(&output_path);
        synthetic
            .grab()
            .expect("isolate injected events from the user's desktop");
        *lock(&backend.virtual_device) = Some(output);
        let key = KeyCode::new(0x45);
        let shared = backend.shared.as_ref();
        shared.key_states.acquire(1, key).expect("capture lease");
        reader
            .grab_idle()
            .expect("grab only the isolated test source");

        let mut send_physical = |reader: &mut ReaderDevice, code: EvKeyCode, value: i32| {
            physical
                .emit(&[InputEvent::new(EventType::KEY.0, code.0, value)])
                .expect("physical event");
            let fd = reader.device().expect("device").as_raw_fd();
            assert!(wait_for_evdev_readable(fd, Duration::from_millis(200)).expect("poll"));
            reader.read_pending(shared).expect("read and forward");
        };

        send_physical(&mut reader, EvKeyCode::KEY_E, 1);
        assert!(backend.is_pressed(key));
        assert!(read_test_key_events(&mut original_observer).is_empty());
        assert!(read_test_key_events(&mut delivered).is_empty());

        // Repeated synthetic transitions must not clear the physical latch.
        let mut events = Vec::new();
        for _ in 0..100 {
            backend.hold_key(key, false);
            assert!(backend.is_pressed(key));
            backend.release_key(key, false);
            assert!(backend.is_pressed(key));
            events.extend(read_test_key_events(&mut synthetic));
        }
        assert_eq!(events.len(), 200);
        assert!(
            events
                .as_chunks::<2>()
                .0
                .iter()
                .all(|pair| *pair == [(EvKeyCode::KEY_E.0, 1), (EvKeyCode::KEY_E.0, 0)])
        );

        send_physical(&mut reader, EvKeyCode::KEY_A, 1);
        send_physical(&mut reader, EvKeyCode::KEY_A, 0);
        assert_eq!(
            read_test_key_events(&mut delivered),
            [(EvKeyCode::KEY_A.0, 1), (EvKeyCode::KEY_A.0, 0)]
        );
        assert!(backend.is_pressed(key));
        assert!(read_test_key_events(&mut original_observer).is_empty());

        shared.key_states.release_owner(1);
        assert!(!shared.key_states.owns_capture(1, key));
        assert!(shared.key_states.has_captures()); // draining the physical hold
        send_physical(&mut reader, EvKeyCode::KEY_E, 0);
        assert!(!backend.is_pressed(key));
        assert!(read_test_key_events(&mut delivered).is_empty());
        assert!(!shared.key_states.has_captures());
        delivered.ungrab().expect("release forwarder observer");
        reader.stop_forwarding();
        original_observer
            .grab()
            .expect("physical device released after capture");
        physical
            .emit(&[
                InputEvent::new(EventType::KEY.0, EvKeyCode::KEY_E.0, 1),
                InputEvent::new(EventType::KEY.0, EvKeyCode::KEY_E.0, 0),
            ])
            .expect("normal physical input");
        assert_eq!(
            read_test_key_events(&mut original_observer),
            [(EvKeyCode::KEY_E.0, 1), (EvKeyCode::KEY_E.0, 0)]
        );
        original_observer
            .ungrab()
            .expect("release original observer");
        synthetic.ungrab().expect("release synthetic observer");
    }

    fn isolated_keyboard(name: &str, id: InputId) -> (VirtualDevice, PathBuf) {
        let keys = AttributeSet::from_iter([EvKeyCode::KEY_E, EvKeyCode::KEY_A]);
        let mut device = VirtualDevice::builder()
            .expect("uinput")
            .name(name)
            .input_id(id)
            .with_keys(&keys)
            .expect("keys")
            .build()
            .expect("isolated keyboard");
        let path = test_virtual_node(&mut device, name);
        (device, path)
    }

    #[test]
    #[ignore = "requires evdev/uinput; uses only isolated virtual keyboards"]
    fn native_remapper_downstream_capture_and_fail_closed() {
        let shared = SharedInputState::default();
        let key = KeyCode::new(0x45);
        let fixture_id = InputId::new(BusType::BUS_USB, 0x534d, 0x43ff, 1);
        let (_upstream, upstream_path) =
            isolated_keyboard("SMU isolated upstream", fixture_id.clone());
        let (mut downstream, downstream_path) = isolated_keyboard(
            "keyd virtual keyboard",
            InputId::new(BusType::BUS_USB, KEYD_VENDOR, KEYD_KEYBOARD_PRODUCT, 1),
        );
        let (_direct, direct_path) = isolated_keyboard("SMU isolated direct", fixture_id);
        let upstream = Arc::new(Mutex::new(
            ReaderDevice::open(upstream_path.clone()).expect("upstream reader"),
        ));
        let downstream_reader = Arc::new(Mutex::new(
            ReaderDevice::open(downstream_path).expect("downstream reader"),
        ));
        let direct = Arc::new(Mutex::new(
            ReaderDevice::open(direct_path).expect("direct reader"),
        ));
        let mut remapper = test_observer(&upstream_path);
        remapper
            .grab()
            .expect("simulate existing remapper ownership");
        assert!(lock(&downstream_reader).is_keyd_keyboard());
        assert!(!lock(&upstream).is_keyd_keyboard());

        // Without a known downstream device, an EBUSY is fatal.
        assert!(capture_readers(&shared, &[&upstream], 1, key, false).is_err());
        assert!(!shared.key_states.has_captures());
        assert!(!lock(&upstream).grabbed);

        // With the downstream route present, capture it AND any directly
        // available keyboard; don't compete with the upstream remapper.
        capture_readers(
            &shared,
            &[&upstream, &direct, &downstream_reader],
            1,
            key,
            true,
        )
        .expect("downstream and direct capture");
        assert!(lock(&upstream).upstream_busy);
        assert!(!lock(&upstream).grabbed);
        assert!(lock(&downstream_reader).grabbed);
        assert!(lock(&direct).grabbed);
        assert!(shared.key_states.owns_capture(1, key));

        let mut forwarded = {
            let mut reader = lock(&downstream_reader);
            let forwarder = reader.forwarder.as_mut().expect("forwarder");
            let path = test_virtual_node(forwarder, FORWARDER_NAME);
            let mut observer = test_observer(&path);
            assert_eq!(observer.input_id().vendor(), SMU_VENDOR);
            assert_eq!(observer.input_id().product(), SMU_FORWARDER_PRODUCT);
            observer.grab().expect("isolate forwarded input");
            drop(reader);
            observer
        };
        for value in [1, 0] {
            downstream
                .emit(&[InputEvent::new(EventType::KEY.0, EvKeyCode::KEY_E.0, value)])
                .expect("downstream E");
            lock(&downstream_reader)
                .read_pending(&shared)
                .expect("capture downstream E");
            assert_eq!(shared.key_states.is_down(key), value == 1);
            assert!(read_test_key_events(&mut forwarded).is_empty());
        }
        // Unrelated input still passes downstream.
        for value in [1, 0] {
            downstream
                .emit(&[InputEvent::new(EventType::KEY.0, EvKeyCode::KEY_A.0, value)])
                .expect("downstream A");
            lock(&downstream_reader)
                .read_pending(&shared)
                .expect("forward A");
        }
        assert_eq!(
            read_test_key_events(&mut forwarded),
            [(EvKeyCode::KEY_A.0, 1), (EvKeyCode::KEY_A.0, 0)]
        );

        // A previously busy source resuming direct delivery invalidates
        // interception rather than silently leaving a bypass.
        lock(&upstream)
            .process_event(
                &shared,
                InputEvent::new(EventType::KEY.0, EvKeyCode::KEY_A.0, 1),
            )
            .expect("simulate remapper releasing its device");
        assert!(shared.capture_faulted.load(Ordering::Acquire));
        assert!(!shared.key_states.owns_capture(1, key));
        forwarded.ungrab().expect("release observer");
        lock(&downstream_reader).stop_forwarding();
        lock(&direct).stop_forwarding();
        remapper.ungrab().expect("release simulated remapper");
    }

    #[test]
    #[ignore = "requires evdev/uinput; no input is emitted"]
    fn native_keyd_retry_checks_output_and_forwarder() {
        let backend = EvdevUinputInputDevice::new();
        let id = InputId::new(BusType::BUS_USB, SMU_VENDOR, SMU_OUTPUT_PRODUCT, 1);
        let (output, output_path) = isolated_keyboard("SMU isolated retry output", id);
        let (_source, source_path) = isolated_keyboard(
            "keyd virtual keyboard",
            InputId::new(BusType::BUS_USB, KEYD_VENDOR, KEYD_KEYBOARD_PRODUCT, 1),
        );
        let mut reader = ReaderDevice::open(source_path).expect("source reader");
        let mut forwarder = create_forwarder(reader.device().expect("source")).expect("forwarder");
        let forward_path = test_virtual_node(&mut forwarder, FORWARDER_NAME);
        reader.forwarder = Some(forwarder);
        *lock(&backend.virtual_device) = Some(output);
        lock(&backend.readers).push(Arc::new(Mutex::new(reader)));
        backend.initialized.store(true, Ordering::Release);
        backend
            .retry_keyd_compatibility()
            .expect("independent output");
        let mut remapper = test_observer(&output_path);
        remapper.grab().expect("simulate grabbed output");
        assert!(backend.retry_keyd_compatibility().is_err());
        remapper.ungrab().expect("release output");
        let mut remapper = test_observer(&forward_path);
        remapper.grab().expect("simulate grabbed forwarder");
        assert!(backend.retry_keyd_compatibility().is_err());
        remapper.ungrab().expect("release forwarder");
        backend
            .retry_keyd_compatibility()
            .expect("both output paths released");
    }

    #[test]
    #[ignore = "requires uinput; no events emitted"]
    fn native_output_ownership_check_rejects_remapper_grab() {
        let (mut output, path) = isolated_keyboard(
            "SMU isolated ownership output",
            InputId::new(BusType::BUS_USB, SMU_VENDOR, SMU_OUTPUT_PRODUCT, 1),
        );
        verify_output_ungrabbed(&mut output).expect("unowned output");
        let mut remapper = test_observer(&path);
        remapper
            .grab()
            .expect("simulate remapper intercepting output");
        let error = verify_output_ungrabbed(&mut output).expect_err("output is intercepted");
        assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
        remapper.ungrab().expect("release simulated remapper");
        verify_output_ungrabbed(&mut output).expect("output available after exclusion");
    }

    #[test]
    fn key_change_notifier_wakes_waiters_without_missing_early_events() {
        use std::sync::mpsc;
        let shared = Arc::new(SharedInputState::default());
        let initial = shared.changes.sequence();
        let (ready_tx, ready_rx) = mpsc::channel();
        let worker_state = Arc::clone(&shared);
        let worker = std::thread::spawn(move || {
            ready_tx.send(()).expect("announce waiter");
            let start = Instant::now();
            worker_state.wait_for_change(initial, Duration::from_secs(1));
            start.elapsed()
        });
        ready_rx
            .recv_timeout(Duration::from_millis(200))
            .expect("waiter started");
        set_key_state_from_evdev(&shared, EvKeyCode::KEY_A.0, true);
        let elapsed = worker.join().expect("waiter joined");
        assert!(
            elapsed < Duration::from_millis(200),
            "physical key wake should be immediate"
        );
        assert_eq!(shared.changes.sequence(), initial + 1);
        // Autorepeat or duplicate states must not generate unnecessary wakeups.
        set_key_state_from_evdev(&shared, EvKeyCode::KEY_A.0, true);
        assert_eq!(shared.changes.sequence(), initial + 1);
        set_key_state_from_evdev(&shared, EvKeyCode::KEY_A.0, false);
        assert_eq!(shared.changes.sequence(), initial + 2);
        // An event before wait_for_change is also visible via the serial.
        shared.wait_for_change(initial, Duration::from_secs(1));
    }

    #[test]
    fn evdev_readiness_wait_wakes_on_input_and_detects_disconnect() {
        let (mut receiver, mut sender) = UnixStream::pair().expect("test stream pair");
        assert!(
            !wait_for_evdev_readable(receiver.as_raw_fd(), Duration::ZERO)
                .expect("empty stream should not be readable")
        );
        sender.write_all(&[42]).expect("write test event");
        assert!(
            wait_for_evdev_readable(receiver.as_raw_fd(), Duration::ZERO)
                .expect("pending event should wake reader")
        );
        let mut data = [0];
        receiver.read_exact(&mut data).expect("read event");
        assert_eq!(data, [42]);
        drop(sender);
        let error = wait_for_evdev_readable(receiver.as_raw_fd(), Duration::ZERO)
            .expect_err("disconnected event stream should stop reader");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    const KEYMAP_FIXTURE: &str = include_str!("../../../../compat/input/linux_keymap.json");

    #[test]
    fn full_linux_keymap_matches_cpp_generated_fixture() {
        let fixture: Value = serde_json::from_str(KEYMAP_FIXTURE)
            .expect("generated C++ keymap fixture should be valid JSON");
        let win_to_evdev = fixture["win_to_evdev"]
            .as_array()
            .expect("win_to_evdev should be an array");
        for case in win_to_evdev {
            let vk = u32::try_from(
                case["vk"]
                    .as_u64()
                    .expect("fixture vk should be an unsigned integer"),
            )
            .expect("fixture vk should fit u32");
            let expected = case["evdev"]
                .as_u64()
                .map(|value| u16::try_from(value).expect("fixture evdev should fit u16"));
            assert_eq!(
                vk_to_evdev(KeyCode::new(vk)).map(|key| key.0),
                expected,
                "VK mapping mismatch for 0x{vk:X}"
            );
        }

        let evdev_to_win = fixture["evdev_to_win"]
            .as_array()
            .expect("evdev_to_win should be an array");
        for case in evdev_to_win {
            let evdev = u16::try_from(
                case["evdev"]
                    .as_u64()
                    .expect("fixture evdev should be an unsigned integer"),
            )
            .expect("fixture evdev should fit u16");
            let expected = u32::try_from(
                case["vk"]
                    .as_u64()
                    .expect("fixture vk should be an unsigned integer"),
            )
            .expect("fixture vk should fit u32");
            assert_eq!(
                evdev_to_vk(evdev).raw(),
                expected,
                "evdev mapping mismatch for {evdev}"
            );
        }
    }

    #[test]
    fn x11_character_map_resolves_plain_and_shifted_ascii() {
        let symbols = [u32::from(b'1'), u32::from(b'!'), 0, 0];
        let mut modifiers = [0_u8; 8];
        modifiers[0] = 50;
        assert_eq!(
            resolve_character_from_x11_maps(b'1', 10, 10, 4, &symbols, &modifiers),
            Some(X11CharacterKey {
                evdev_key: 2,
                modifier_evdev_keys: vec![]
            })
        );
        assert_eq!(
            resolve_character_from_x11_maps(b'!', 10, 10, 4, &symbols, &modifiers),
            Some(X11CharacterKey {
                evdev_key: 2,
                modifier_evdev_keys: vec![42]
            })
        );
    }

    #[test]
    fn x11_character_map_uses_mod5_iso_level3_shift() {
        let minimum = 8_u8;
        let maximum = 92_u8;
        let width = 4_usize;
        let mut symbols = vec![0_u32; usize::from(maximum - minimum + 1) * width];
        let q = usize::from(24 - minimum) * width;
        symbols[q..q + width].copy_from_slice(&[
            u32::from(b'q'),
            u32::from(b'Q'),
            u32::from(b'@'),
            u32::from(b'#'),
        ]);
        let level3 = usize::from(92 - minimum) * width;
        symbols[level3] = XK_ISO_LEVEL3_SHIFT;
        let mut modifiers = [0_u8; 8];
        modifiers[0] = 50;
        modifiers[7] = 92;

        assert_eq!(
            resolve_character_from_x11_maps(b'@', minimum, maximum, 4, &symbols, &modifiers,),
            Some(X11CharacterKey {
                evdev_key: 16,
                modifier_evdev_keys: vec![84]
            })
        );
        assert_eq!(
            resolve_character_from_x11_maps(b'#', minimum, maximum, 4, &symbols, &modifiers,),
            Some(X11CharacterKey {
                evdev_key: 16,
                modifier_evdev_keys: vec![42, 84]
            })
        );
    }

    #[test]
    fn key_state_trait_forwards_pressed_and_transient_binding_inputs() {
        let device = EvdevUinputInputDevice::new();
        set_key_state_from_evdev(&device.shared, EvKeyCode::KEY_A.0, true);
        device
            .shared
            .pending_binding_input
            .store(KeyCode::MOUSE_WHEEL_UP.raw(), Ordering::Release);
        let state: &dyn KeyState = &device;
        assert_eq!(state.current_pressed_key(), Some(KeyCode::A));
        assert_eq!(
            state.consume_next_transient_input(),
            Some(KeyCode::MOUSE_WHEEL_UP)
        );
        assert_eq!(state.consume_next_transient_input(), None);
    }

    #[test]
    fn representative_vk_to_evdev_mapping_matches_cpp() {
        assert_eq!(vk_to_evdev(KeyCode::SPACE), Some(EvKeyCode::KEY_SPACE));
        assert_eq!(vk_to_evdev(KeyCode::MBUTTON), Some(EvKeyCode::BTN_MIDDLE));
        assert_eq!(vk_to_evdev(KeyCode::new(0x58)), Some(EvKeyCode::KEY_X));
        assert_eq!(vk_to_evdev(KeyCode::new(0x74)), Some(EvKeyCode::KEY_F5));
        assert_eq!(vk_to_evdev(KeyCode::LSHIFT), Some(EvKeyCode::KEY_LEFTSHIFT));
        assert_eq!(
            vk_to_evdev(KeyCode::RCONTROL),
            Some(EvKeyCode::KEY_RIGHTCTRL)
        );
        assert_eq!(vk_to_evdev(KeyCode::MOUSE_WHEEL_UP), None);
        assert_eq!(vk_to_evdev(KeyCode::new(0x0F)), None);
    }

    #[test]
    fn evdev_modifier_sides_collapse_to_cpp_generic_state_keys() {
        assert_eq!(evdev_to_vk(EvKeyCode::KEY_LEFTSHIFT.0), KeyCode::SHIFT);
        assert_eq!(evdev_to_vk(EvKeyCode::KEY_RIGHTSHIFT.0), KeyCode::SHIFT);
        assert_eq!(evdev_to_vk(EvKeyCode::KEY_LEFTCTRL.0), KeyCode::CONTROL);
        assert_eq!(evdev_to_vk(EvKeyCode::KEY_RIGHTALT.0), KeyCode::MENU);
    }

    #[test]
    fn mouse_button_mapping_matches_cpp() {
        assert_eq!(evdev_to_vk(EvKeyCode::BTN_LEFT.0), KeyCode::LBUTTON);
        assert_eq!(evdev_to_vk(EvKeyCode::BTN_RIGHT.0), KeyCode::RBUTTON);
        assert_eq!(evdev_to_vk(EvKeyCode::BTN_MIDDLE.0), KeyCode::MBUTTON);
        assert_eq!(evdev_to_vk(EvKeyCode::BTN_SIDE.0), KeyCode::XBUTTON1);
        assert_eq!(evdev_to_vk(EvKeyCode::BTN_EXTRA.0), KeyCode::XBUTTON2);
    }

    #[test]
    fn unknown_evdev_key_uses_cpp_unassigned_vk() {
        assert_eq!(evdev_to_vk(0x2fe), KeyCode::new(0x0F));
    }

    #[test]
    fn interactive_event_classification_matches_cpp() {
        assert_eq!(
            classify_interactive_event(&InputEvent::new(EventType::KEY.0, EvKeyCode::KEY_A.0, 1)),
            (true, false)
        );
        assert_eq!(
            classify_interactive_event(&InputEvent::new(
                EventType::RELATIVE.0,
                RelativeAxisCode::REL_WHEEL.0,
                -1,
            )),
            (false, true)
        );
        assert_eq!(
            classify_interactive_event(&InputEvent::new(
                EventType::KEY.0,
                EvKeyCode::BTN_LEFT.0,
                1,
            )),
            (false, true)
        );
        assert_eq!(
            classify_interactive_event(&InputEvent::new(EventType::KEY.0, EvKeyCode::KEY_A.0, 0)),
            (false, false)
        );
    }

    #[test]
    fn physical_key_state_and_wheel_transient_use_separate_paths() {
        let shared = SharedInputState::default();
        set_key_state_from_evdev(&shared, EvKeyCode::KEY_A.0, true);
        assert!(shared.key_states.is_down(KeyCode::A));
        assert_eq!(
            shared.pending_binding_input.load(Ordering::Acquire),
            KeyCode::NONE.raw()
        );
    }
}
