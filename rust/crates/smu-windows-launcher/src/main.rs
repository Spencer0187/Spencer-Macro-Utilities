#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(all(target_os = "windows", test))]
#[path = "../../smu-app/src/windows_install_guard.rs"]
mod application_guard;
#[cfg(target_os = "windows")]
mod install;
#[cfg(all(target_os = "windows", test))]
#[test]
fn portable_test_binary_is_not_managed_installation() {
    assert!(matches!(application_guard::acquire(), Ok(None)));
}
#[cfg(target_os = "windows")]
mod integration;

#[cfg(target_os = "windows")]
fn main() {
    if let Err(error) = install::run() {
        eprintln!("{error}");
        if !std::env::args_os().any(|arg| arg == "--quiet") {
            integration::message(&error, true);
        }
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("SMU launcher is Windows-only.");
}
