//! Interactive native Windows HID smoke test. Run in the active desktop, not an
//! SSH service session. The operator supplies physical input (e.g. QEMU sendkey).
#![cfg(target_os = "windows")]
#![allow(clippy::expect_used)]

use smu_core::KeyCode;
use smu_input::{InputInjector, KeyState, windows::WindowsKeyState};
use smu_scripting::{LuaScriptInstance, LuaStopHandle, ScriptInstanceConfig, ScriptServices};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(vkey: i32) -> i16;
}

fn delivered(key: KeyCode) -> bool {
    // SAFETY: GetAsyncKeyState reads the active desktop's asynchronous key state.
    unsafe {
        GetAsyncKeyState(i32::try_from(key.raw()).expect("valid virtual key")).cast_unsigned()
            & 0x8000
            != 0
    }
}

fn phase(name: &str) {
    let dir = std::env::var_os("SMU_NATIVE_CAPTURE_TEST_DIR").expect("test directory");
    std::fs::write(std::path::PathBuf::from(dir).join("phase.txt"), name).expect("phase");
    println!("PHASE {name}");
}

fn wait_until(what: &str, timeout: Duration, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < timeout, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "requires interactive Windows desktop and an operator supplying HID input"]
#[allow(clippy::too_many_lines)]
fn native_hid_capture_repeat_and_cleanup() {
    let input = Arc::new(WindowsKeyState::new());
    let e = KeyCode::new(0x45);
    let a = KeyCode::A;
    let deadline = Duration::from_secs(12);
    assert!(smu_input::windows::keyboard_activity_hook_ready());
    assert!(!input.is_pressed(e));

    phase("baseline");
    wait_until("physical E down", deadline, || input.is_pressed(e));
    wait_until("normal delivery", deadline, || delivered(e));
    wait_until("physical E up", deadline, || !input.is_pressed(e));
    wait_until("normal release", deadline, || !delivered(e));

    input.capture_key(1, e).expect("capture E");
    assert!(input.capture_key(2, e).is_err());
    phase("capture");
    wait_until("captured physical E down", deadline, || input.is_pressed(e));
    assert!(!delivered(e), "physical E leaked into OS state");
    for _ in 0..20 {
        input.hold_key(e, false);
        wait_until("injected down", deadline, || delivered(e));
        assert!(input.is_pressed(e), "synthetic down cleared physical state");
        input.release_key(e, false);
        wait_until("injected up", deadline, || !delivered(e));
        assert!(input.is_pressed(e), "synthetic up cleared physical state");
    }
    // Drop the lease mid-hold: the real key must remain suppressed until release.
    input.release_captured_keys(1);
    assert!(!input.capture_is_active(1, e));
    assert!(input.capture_key(2, e).is_err());
    wait_until("drained physical release", deadline, || !input.is_pressed(e));
    assert!(!delivered(e));
    input.capture_key(2, e).expect("acquire after drain");
    input.release_captured_keys(2);

    let services = ScriptServices { input: Some(input.clone()), ..Default::default() };
    let mut instance = LuaScriptInstance::new(ScriptInstanceConfig::new("3.4.0"), services)
        .expect("real Lua instance");
    instance
        .load_source(
            b"function onExecute() input.repeatWhileHeld('E','E',25,25) end",
            "native-repeat.lua",
        )
        .expect("load script");
    let owner = instance.execution_context().owner_token();
    let stop = instance.stop_handle();
    let observer = input.clone();
    let watch = std::thread::spawn(move || {
        struct CancelOnDrop(LuaStopHandle);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.request_cancel();
            }
        }
        let _cancel = CancelOnDrop(stop.clone());
        wait_until("Lua capture lease", deadline, || observer.capture_is_active(owner, e));
        phase("lua_repeat");
        wait_until("Lua physical E down", deadline, || observer.is_pressed(e));
        let mut downs = 0;
        let mut ups = 0;
        let mut last = false;
        let started = Instant::now();
        while observer.is_pressed(e) {
            assert!(started.elapsed() < deadline, "physical E never released");
            let current = delivered(e);
            if current != last {
                if current {
                    downs += 1;
                } else {
                    ups += 1;
                }
                last = current;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        wait_until("Lua released synthetic key", Duration::from_millis(250), || !delivered(e));
        println!("Lua delivered transitions: down={downs} up={ups}");
        assert!(downs >= 5 && ups >= 4, "same-key repeat did not reach Windows");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!delivered(e), "script continued after release");

        phase("lua_cancel");
        wait_until("second physical E down", deadline, || observer.is_pressed(e));
        wait_until("second injected E down", deadline, || delivered(e));
        let start = Instant::now();
        stop.request_cancel();
        wait_until("cancelled output release", Duration::from_millis(250), || !delivered(e));
        println!("Cancellation to output release: {:?}", start.elapsed());
    });
    let result = instance.execute();
    watch.join().expect("observer");
    assert!(result.is_err(), "expected cancellation");
    assert!(!instance.execution_context().has_capture_activity());
    assert!(!input.capture_is_active(owner, e));
    wait_until("physical E release after cancel", deadline, || !input.is_pressed(e));
    assert!(!delivered(e));

    phase("after_cleanup");
    wait_until("unrelated physical A", deadline, || input.is_pressed(a));
    wait_until("unrelated delivered A", deadline, || delivered(a));
    wait_until("unrelated release", deadline, || !input.is_pressed(a));
    input.hold_key(e, false);
    wait_until("synthetic-only E delivered", deadline, || delivered(e));
    assert!(!input.is_pressed(e), "synthetic-only E was classified as physical");
    input.release_key(e, false);
    wait_until("synthetic E released", deadline, || !delivered(e));
    phase("passed");
}
