//! The downloaded executable is a self-contained, per-user installer/launcher.
//! Settings are intentionally outside the owned installation directory.
use crate::integration;
use sha2::{Digest, Sha256};
use smu_updater::{
    WindowsFileVersion, extract_windows_bundle, require_matching_authenticode_signer,
    windows_bundle_file_sha256, windows_file_version,
};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

const PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/runtime.smu"));
const RELEASE: bool = option_env!("SMU_LAUNCHER_SIGNED").is_some();
const VERSION: &str = include_str!("../../../../version");
pub const APP: &str = "Spencer-Macro-Utilities.exe";
pub const LAUNCHER: &str = "SMU-Uninstall.exe";
const MARKER: &str = "SMU-Installation.txt";
const MAGIC: &str = "Spencer Macro Utilities managed installation";
const RUNTIME: &str = "Spencer-Macro-Utilities";
type Result<T> = std::result::Result<T, String>;

#[derive(Debug)]
pub struct Layout {
    pub root: PathBuf,
    pub runtime: PathBuf,
    pub backup: PathBuf,
    pub stage: PathBuf,
    pub operation_lock: PathBuf,
    pub runtime_lock: PathBuf,
}

impl Layout {
    pub fn new(parent: &Path) -> Self {
        let root = parent.join("Spencer Macro Utilities");
        Self {
            runtime: root.join(RUNTIME),
            root,
            backup: parent.join(".smu-install-backup"),
            stage: parent.join(".smu-install-stage"),
            operation_lock: parent.join(".smu-install-operation.lock"),
            runtime_lock: parent.join(".smu-runtime.lock"),
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn io_error(label: &str, error: std::io::Error) -> String {
    format!("{label}: {error}")
}

fn plain(path: &Path, directory: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || (directory && !meta.is_dir())
                || (!directory && !meta.is_file()) =>
        {
            Err(format!(
                "SMU refused an unexpected or redirected path: {}",
                smu_core::display_path(path)
            ))
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("Could not inspect installation", error)),
    }
}

fn owned(root: &Path) -> Result<bool> {
    if !plain(root, true)? {
        return Ok(false);
    }
    let marker = root.join(MARKER);
    if !plain(&marker, false)?
        || fs::read_to_string(marker)
            .map_err(|e| io_error("Read installation marker", e))?
            .lines()
            .next()
            != Some(MAGIC)
    {
        return Err(format!(
            "SMU will not modify an unrecognized directory: {}",
            smu_core::display_path(root)
        ));
    }
    Ok(true)
}

fn plain_tree(path: &Path) -> Result<()> {
    if !plain(path, true)? {
        return Err("Missing installation directory.".to_owned());
    }
    for entry in fs::read_dir(path).map_err(|e| io_error("Inspect directory", e))? {
        let entry = entry.map_err(|e| io_error("Inspect file", e))?;
        let metadata =
            fs::symlink_metadata(entry.path()).map_err(|e| io_error("Inspect metadata", e))?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "SMU refused redirected installation entry: {}",
                smu_core::display_path(&entry.path())
            ));
        }
        if metadata.is_dir() {
            plain_tree(&entry.path())?;
        } else if !metadata.is_file() {
            return Err("Unexpected installation entry.".to_owned());
        }
    }
    Ok(())
}

fn remove_owned(path: &Path) -> Result<()> {
    if !owned(path)? {
        return Ok(());
    }
    plain_tree(path)?;
    let marker = path.join(MARKER);
    let marker_contents = fs::read(&marker).map_err(|e| io_error("Read installation marker", e))?;
    // Keep the ownership marker until all other entries have been removed.
    // Windows can reject deletion of an in-use DLL, driver or executable.
    for entry in fs::read_dir(path).map_err(|e| io_error("Inspect installation", e))? {
        let entry = entry.map_err(|e| io_error("Inspect entry", e))?;
        if entry.file_name() == MARKER {
            continue;
        }
        let result = if entry.file_type().map_err(|e| io_error("Inspect entry type", e))?.is_dir() {
            fs::remove_dir_all(entry.path())
        } else {
            fs::remove_file(entry.path())
        };
        result.map_err(|e| io_error("Remove owned installation entry", e))?;
    }
    fs::remove_file(&marker).map_err(|e| io_error("Remove installation marker", e))?;
    if let Err(error) = fs::remove_dir(path) {
        // A final directory deletion can also fail. Restore ownership without
        // overwriting any file created in the meantime.
        if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(&marker) {
            use std::io::Write;
            let _ = file.write_all(&marker_contents);
        }
        return Err(io_error("Remove owned installation directory", error));
    }
    Ok(())
}

// Old launchers could delete the marker before failing to remove a locked
// file. Never delete an unmarked directory; preserve it under a distinct
// sibling name instead, so a fresh transaction can proceed.
fn retire_scratch(path: &Path) -> Result<()> {
    if !plain(path, true)? {
        return Ok(());
    }
    if remove_owned(path).is_ok() {
        return Ok(());
    }
    plain_tree(path)?;
    let parent = path.parent().ok_or("Missing installation parent.")?;
    let name = path.file_name().and_then(|name| name.to_str()).ok_or("Invalid scratch path.")?;
    for index in 0..1000 {
        let preserved = parent.join(format!("{name}.preserved-{index}"));
        match fs::symlink_metadata(&preserved) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error("Inspect preserved backup path", error)),
        }
        // Windows rename does not replace an existing destination directory.
        return fs::rename(path, &preserved).map_err(|error| {
            format!("Could not preserve the previous installation at {}: {error}. Close SMU and restart Windows before retrying. No unrecognized files were deleted.", smu_core::display_path(path))
        });
    }
    Err("Too many preserved SMU installation directories.".to_owned())
}

fn exclusive(path: &Path, wait: Duration) -> Result<File> {
    let start = Instant::now();
    loop {
        let _ = plain(path, false)?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path)
        {
            Ok(file) => return Ok(file),
            Err(error) if error.raw_os_error() == Some(32) && start.elapsed() < wait => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                return Err(io_error(
                    "SMU is busy; close the running application and try again",
                    error,
                ));
            }
        }
    }
}

fn parse_version(value: &str) -> Option<WindowsFileVersion> {
    let mut parts = value.trim().split('.');
    let version = WindowsFileVersion {
        major: parts.next()?.parse().ok()?,
        minor: parts.next()?.parse().ok()?,
        patch: parts.next()?.parse().ok()?,
        revision: 0,
    };
    parts.next().is_none().then_some(version)
}

fn version_text(version: WindowsFileVersion) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

fn installed_version(layout: &Layout) -> Result<Option<WindowsFileVersion>> {
    if !owned(&layout.root)? {
        return Ok(None);
    }
    // The marker is a fallback when the runtime PE has been damaged.
    let marker = fs::read_to_string(layout.root.join(MARKER))
        .map_err(|e| io_error("Read installed version", e))?;
    let recorded =
        marker.lines().nth(1).and_then(parse_version).ok_or("Invalid installation marker.")?;
    if !plain(&layout.runtime, true)? || !plain(&layout.runtime.join(APP), false)? {
        return Ok(Some(recorded));
    }
    Ok(Some(
        windows_file_version(&layout.runtime.join(APP))
            .map_or(recorded, |actual| actual.max(recorded)),
    ))
}

fn matches_launcher(installed: &Path, source: &Path) -> Result<bool> {
    if !plain(installed, false)? {
        return Ok(false);
    }
    if installed.canonicalize().ok() == source.canonicalize().ok() {
        return Ok(true);
    }
    let installed_bytes =
        fs::read(installed).map_err(|e| io_error("Read installed launcher", e))?;
    let source_bytes = fs::read(source).map_err(|e| io_error("Read downloaded launcher", e))?;
    Ok(installed_bytes == source_bytes)
}

fn matches_payload(runtime: &Path, payload: &[u8]) -> Result<bool> {
    if !plain(runtime, true)? {
        return Ok(false);
    }
    plain_tree(runtime)?;
    let hashes = windows_bundle_file_sha256(payload).map_err(|e| e.to_string())?;
    let mut buffer = vec![0_u8; 64 * 1024];
    for (relative, expected) in hashes {
        let path = runtime.join(relative);
        if !plain(&path, false)? {
            return Ok(false);
        }
        let mut file = File::open(path).map_err(|e| io_error("Read installed runtime", e))?;
        let mut hash = Sha256::new();
        loop {
            let read = file.read(&mut buffer).map_err(|e| io_error("Hash installed runtime", e))?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
        if <[u8; 32]>::from(hash.finalize()) != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

fn recover(layout: &Layout) -> Result<()> {
    if plain(&layout.backup, true)? {
        // Only a recognized backup can be restored as an installation.
        if !owned(&layout.root)? && matches!(owned(&layout.backup), Ok(true)) {
            plain_tree(&layout.backup)?;
            fs::rename(&layout.backup, &layout.root)
                .map_err(|e| io_error("Restore previous installation", e))?;
        } else {
            retire_scratch(&layout.backup)?;
        }
    }
    retire_scratch(&layout.stage)
}

fn stage(
    layout: &Layout,
    payload: &[u8],
    launcher: &Path,
    version: WindowsFileVersion,
    signed: bool,
) -> Result<()> {
    fs::create_dir(&layout.stage)
        .map_err(|e| io_error("Create installation staging directory", e))?;
    // Mark only the fresh directory we just created; recovery never deletes unowned paths.
    fs::write(layout.stage.join(MARKER), format!("{MAGIC}\n{}\n", version_text(version)))
        .map_err(|e| io_error("Mark staging directory", e))?;
    let unpack = layout.stage.join("unpack");
    let runtime = extract_windows_bundle(payload, &unpack).map_err(|e| e.to_string())?;
    let app = runtime.join(APP);
    if windows_file_version(&app).map_err(|e| e.to_string())? != version
        || windows_file_version(&runtime.join("SMU-Update-Helper.exe"))
            .map_err(|e| e.to_string())?
            != version
    {
        return Err("Embedded runtime version does not match the launcher.".to_owned());
    }
    if signed {
        for name in [APP, "SMU-Update-Helper.exe"] {
            require_matching_authenticode_signer(launcher, &runtime.join(name))
                .map_err(|e| e.to_string())?;
        }
    }
    fs::rename(runtime, layout.stage.join(RUNTIME))
        .map_err(|e| io_error("Stage application", e))?;
    fs::remove_dir(unpack).map_err(|e| io_error("Clean extraction directory", e))?;
    fs::copy(launcher, layout.stage.join(LAUNCHER))
        .map_err(|e| io_error("Stage uninstaller", e))?;
    Ok(())
}

fn activate(layout: &Layout) -> Result<()> {
    let previous = owned(&layout.root)?;
    if previous {
        plain_tree(&layout.root)?;
        fs::rename(&layout.root, &layout.backup)
            .map_err(|e| io_error("Back up existing SMU installation", e))?;
    }
    if let Err(error) = fs::rename(&layout.stage, &layout.root) {
        if previous {
            fs::rename(&layout.backup, &layout.root).map_err(|restore| {
                format!("Install failed: {error}. Previous installation remains at {} (restore failed: {restore}).", smu_core::display_path(&layout.backup))
            })?;
        }
        return Err(io_error("Activate installation", error));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Install,
    Upgrade,
    Repair,
    Relaunch,
    Newer,
}

fn decide(
    installed: Option<WindowsFileVersion>,
    version: WindowsFileVersion,
    intact: bool,
) -> Decision {
    match installed {
        None => Decision::Install,
        Some(current) if current > version => Decision::Newer,
        Some(current) if current < version => Decision::Upgrade,
        Some(_) if intact => Decision::Relaunch,
        Some(_) => Decision::Repair,
    }
}

fn launch(runtime: &Path) -> Result<()> {
    let app = runtime.join(APP);
    Command::new(&app)
        .current_dir(runtime)
        .spawn()
        .map_err(|e| io_error("Launch Spencer Macro Utilities", e))?;
    Ok(())
}

fn ensure_runtime(
    layout: &Layout,
    payload: &[u8],
    launcher: &Path,
    version: WindowsFileVersion,
    signed: bool,
) -> Result<Decision> {
    // Recover an interrupted activation before reading the installed version.
    // If a current installation exists, cleanup can wait until we actually
    // need to replace it, and must not prevent an ordinary relaunch.
    if !owned(&layout.root)? && (plain(&layout.backup, true)? || plain(&layout.stage, true)?) {
        let _runtime = exclusive(&layout.runtime_lock, Duration::ZERO)?;
        recover(layout)?;
    }
    let installed = installed_version(layout)?;
    let intact = installed == Some(version)
        && matches_payload(&layout.runtime, payload)?
        && matches_launcher(&layout.root.join(LAUNCHER), launcher)?;
    let decision = decide(installed, version, intact);
    if !matches!(decision, Decision::Relaunch | Decision::Newer) {
        let runtime_guard = exclusive(&layout.runtime_lock, Duration::ZERO)?;
        recover(layout)?;
        if let Err(error) = stage(layout, payload, launcher, version, signed) {
            let _ = remove_owned(&layout.stage);
            return Err(error);
        }
        activate(layout)?;
        // The new directory is now complete. If registration fails, a subsequent
        // run repairs registration without needing to rewrite the runtime.
        // Activation has already succeeded. Failure to clean an old directory
        // must not turn the successful installation into a fatal error.
        let _ = retire_scratch(&layout.backup);
        drop(runtime_guard);
    }
    Ok(decision)
}

fn install_or_launch(
    layout: &Layout,
    payload: &[u8],
    launcher: &Path,
    version: WindowsFileVersion,
    signed: bool,
    install_only: bool,
) -> Result<Decision> {
    let _operation = exclusive(&layout.operation_lock, Duration::from_secs(10))?;
    let decision = ensure_runtime(layout, payload, launcher, version, signed)?;
    let installed = installed_version(layout)?;
    if decision == Decision::Newer {
        if install_only {
            return Ok(decision);
        }
        // Use the newer downloaded launcher retained at installation time. It
        // checks its own payload and can repair the installation if necessary.
        let newer = layout.root.join(LAUNCHER);
        if !plain(&newer, false)?
            || Some(windows_file_version(&newer).map_err(|e| e.to_string())?) != installed
        {
            return Err("A newer version of SMU is installed. Open it from the Start Menu, or download its matching release.".to_owned());
        }
        if signed {
            require_matching_authenticode_signer(launcher, &newer).map_err(|e| e.to_string())?;
        }
        if integration::confirm_newer(
            &version_text(version),
            &installed.map_or_else(String::new, version_text),
        ) {
            Command::new(newer).spawn().map_err(|e| io_error("Launch newer SMU", e))?;
        }
        return Ok(decision);
    }
    integration::register(layout, &version_text(version))?;
    if !install_only {
        // A running installed instance already satisfies the launch request.
        match exclusive(&layout.runtime_lock, Duration::ZERO) {
            Ok(guard) => {
                drop(guard);
                launch(&layout.runtime)?;
            }
            Err(_) => integration::focus_running(&layout.runtime.join(APP)),
        }
    }
    Ok(decision)
}

fn uninstall(
    layout: &Layout,
    current: &Path,
    quiet: bool,
    expected_creation: Option<u64>,
) -> Result<()> {
    let _operation = exclusive(&layout.operation_lock, Duration::from_secs(10))?;
    let _runtime = exclusive(&layout.runtime_lock, Duration::ZERO)?;
    recover(layout)?;
    if !owned(&layout.root)? {
        return integration::unregister();
    }
    let creation = fs::symlink_metadata(&layout.root)
        .map_err(|e| io_error("Inspect owned installation", e))?
        .creation_time();
    if expected_creation.is_some_and(|expected| expected != creation) {
        return Err(
            "The installation changed while uninstall was pending. Nothing was removed.".to_owned()
        );
    }
    if !quiet && !integration::confirm_uninstall() {
        return Ok(());
    }
    plain_tree(&layout.root)?;
    // Running images cannot reliably be deleted. A copy outside the owned
    // directory waits for this image to exit and then performs uninstallation.
    if current.canonicalize().ok() == layout.root.join(LAUNCHER).canonicalize().ok() {
        integration::detach_uninstaller(current, creation)?;
        return Ok(());
    }
    remove_owned(&layout.root)?;
    integration::unregister()
}

pub fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let current = std::env::current_exe().map_err(|e| io_error("Locate launcher", e))?;
    let parent = integration::local_app_data()?.join("Programs");
    fs::create_dir_all(&parent)
        .map_err(|e| io_error("Create per-user application directory", e))?;
    let _ = plain(&parent, true)?;
    let layout = Layout::new(&parent);
    if args.first().is_some_and(|arg| arg == "--uninstall-detached") {
        let pid = args
            .get(1)
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or("Missing uninstaller parent PID.")?;
        if !integration::is_detached(&current) {
            return Err("Detached uninstall must run from its temporary directory.".to_owned());
        }
        let creation = args
            .get(2)
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or("Missing installation identity.")?;
        integration::wait_for_exit(pid)?;
        let result = uninstall(&layout, &current, true, Some(creation));
        integration::cleanup_detached(&current);
        return result;
    }
    if args.iter().any(|arg| arg == "--uninstall") {
        return uninstall(&layout, &current, args.iter().any(|arg| arg == "--quiet"), None);
    }
    if PAYLOAD.is_empty() {
        return Err("This developer launcher has no embedded SMU runtime.".to_owned());
    }
    if RELEASE {
        smu_updater::verify_authenticode_signature(&current).map_err(|e| e.to_string())?;
    }
    let version = parse_version(VERSION).ok_or("Invalid launcher version.")?;
    let decision = install_or_launch(
        &layout,
        PAYLOAD,
        &current,
        version,
        RELEASE,
        args.iter().any(|arg| arg == "--install-only"),
    )?;
    if decision == Decision::Newer && args.iter().any(|arg| arg == "--install-only") {
        return Err("A newer version is installed; downgrade refused.".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    #[test]
    fn version_decisions() {
        let old = parse_version("3.3.1").expect("version");
        let new = parse_version("3.4.0").expect("version");
        assert_eq!(decide(None, new, false), Decision::Install);
        assert_eq!(decide(Some(old), new, false), Decision::Upgrade);
        assert_eq!(decide(Some(new), new, true), Decision::Relaunch);
        assert_eq!(decide(Some(new), new, false), Decision::Repair);
        assert_eq!(decide(Some(new), old, false), Decision::Newer);
    }
    #[test]
    fn native_embedded_runtime_install_relaunch_repair_and_recovery() {
        if PAYLOAD.is_empty() {
            return;
        }
        let parent =
            std::env::temp_dir().join(format!("smu-launcher-lifecycle-{}", std::process::id()));
        fs::create_dir(&parent).expect("test root");
        let layout = Layout::new(&parent);
        let version = parse_version(VERSION).expect("version");
        let launcher = std::env::current_exe().expect("test executable");
        let profile = parent.join("SMCSettings.json");
        fs::write(&profile, b"existing settings").expect("profile fixture");
        let start = Instant::now();
        assert_eq!(
            ensure_runtime(&layout, PAYLOAD, &launcher, version, false).expect("fresh install"),
            Decision::Install
        );
        eprintln!("Native embedded installation: {:?}", start.elapsed());
        assert!(matches_payload(&layout.runtime, PAYLOAD).expect("verify runtime"));
        let before =
            fs::metadata(layout.root.join(MARKER)).expect("marker").modified().expect("mtime");
        let start = Instant::now();
        assert_eq!(
            ensure_runtime(&layout, PAYLOAD, &launcher, version, false).expect("same version"),
            Decision::Relaunch
        );
        eprintln!("Native same-version check: {:?}", start.elapsed());
        assert_eq!(
            fs::metadata(layout.root.join(MARKER)).expect("marker").modified().expect("mtime"),
            before
        );
        {
            let older = WindowsFileVersion { major: 0, minor: 0, patch: 1, revision: 0 };
            let app = layout.runtime.join(APP);
            let mut old_pe = fs::read(&app).expect("installed PE");
            let ms = (u32::from(version.major) << 16) | u32::from(version.minor);
            let ls = (u32::from(version.patch) << 16) | u32::from(version.revision);
            let pattern: Vec<u8> = [0xfeef_04bdu32, 0x0001_0000, ms, ls, ms, ls]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            let offset = old_pe
                .windows(pattern.len())
                .position(|bytes| bytes == pattern)
                .expect("VS_FIXEDFILEINFO")
                + 8;
            old_pe[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());
            old_pe[offset + 4..offset + 8].copy_from_slice(&(1u32 << 16).to_le_bytes());
            fs::write(&app, old_pe).expect("simulate older installed PE version");
            fs::write(layout.root.join(MARKER), format!("{MAGIC}\n0.0.1\n")).expect("older marker");
            assert_eq!(windows_file_version(&app).expect("read older PE"), older);
            assert_eq!(
                ensure_runtime(&layout, PAYLOAD, &launcher, version, false).expect("upgrade"),
                Decision::Upgrade
            );
            assert!(matches_payload(&layout.runtime, PAYLOAD).expect("verify upgraded runtime"));
        }
        fs::create_dir(&layout.backup).expect("legacy orphan");
        fs::write(layout.backup.join("WinDivert64.sys"), b"preserve").expect("orphan fixture");
        fs::write(layout.runtime.join("assets/LSANS.TTF"), b"damaged").expect("damage fixture");
        assert_eq!(
            ensure_runtime(&layout, PAYLOAD, &launcher, version, false).expect("repair"),
            Decision::Repair
        );
        assert!(matches_payload(&layout.runtime, PAYLOAD).expect("verify repaired runtime"));
        let older = WindowsFileVersion { major: 0, minor: 0, patch: 1, revision: 0 };
        assert_eq!(
            ensure_runtime(&layout, PAYLOAD, &launcher, older, false).expect("downgrade refused"),
            Decision::Newer
        );
        let running = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&layout.runtime_lock)
            .expect("running application");
        fs::write(layout.runtime.join("assets/LSANS.TTF"), b"damaged").expect("damage fixture");
        assert!(ensure_runtime(&layout, PAYLOAD, &launcher, version, false).is_err());
        drop(running);
        assert_eq!(
            ensure_runtime(&layout, PAYLOAD, &launcher, version, false).expect("repair"),
            Decision::Repair
        );
        fs::rename(&layout.root, &layout.backup).expect("simulate interrupted activation");
        assert_eq!(
            ensure_runtime(&layout, PAYLOAD, &launcher, version, false).expect("recover backup"),
            Decision::Relaunch
        );
        remove_owned(&layout.root).expect("uninstall");
        assert!(!layout.root.exists());
        assert_eq!(fs::read(&profile).expect("settings"), b"existing settings");
        fs::remove_dir_all(parent).expect("cleanup");
    }

    #[test]
    fn failed_cleanup_keeps_marker_and_preserves_legacy_orphans() {
        let parent =
            std::env::temp_dir().join(format!("smu-launcher-cleanup-{}", std::process::id()));
        fs::create_dir(&parent).expect("test root");
        let layout = Layout::new(&parent);
        fs::create_dir(&layout.backup).expect("backup");
        let marker = layout.backup.join(MARKER);
        fs::write(&marker, format!("{MAGIC}\n3.4.0\n")).expect("marker");
        let locked = layout.backup.join("WinDivert64.sys");
        fs::write(&locked, b"locked fixture").expect("fixture");
        let handle =
            OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&locked).expect("lock");
        assert!(remove_owned(&layout.backup).is_err());
        assert!(owned(&layout.backup).expect("ownership retained"));
        drop(handle);

        // Simulate the old launcher's partially deleted backup.
        fs::remove_file(&marker).expect("legacy missing marker");
        retire_scratch(&layout.backup).expect("preserve orphan");
        assert!(!layout.backup.exists());
        let saved = parent.join(".smu-install-backup.preserved-0");
        assert_eq!(
            fs::read(saved.join("WinDivert64.sys")).expect("preserved file"),
            b"locked fixture"
        );
        fs::remove_dir_all(parent).expect("cleanup");
    }

    #[test]
    fn rejects_unowned_installation_directory() {
        let parent =
            std::env::temp_dir().join(format!("smu-launcher-unowned-{}", std::process::id()));
        let layout = Layout::new(&parent);
        fs::create_dir_all(&layout.root).expect("test root");
        let file = layout.root.join("user-file.txt");
        fs::write(&file, b"preserve").expect("user fixture");
        assert!(installed_version(&layout).is_err());
        assert!(remove_owned(&layout.root).is_err());
        assert_eq!(fs::read(&file).expect("user data"), b"preserve");
        fs::remove_dir_all(parent).expect("cleanup");
    }

    #[test]
    fn runtime_lock_blocks_replacement_until_app_exits() {
        let path =
            std::env::temp_dir().join(format!("smu-runtime-test-{}.lock", std::process::id()));
        let writer = exclusive(&path, Duration::ZERO).expect("writer");
        assert!(OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path).is_err());
        drop(writer);
        let reader =
            OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path).expect("runtime");
        assert!(exclusive(&path, Duration::ZERO).is_err());
        drop(reader);
        assert!(exclusive(&path, Duration::ZERO).is_ok());
        fs::remove_file(path).expect("cleanup");
    }
}
