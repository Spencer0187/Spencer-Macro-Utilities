//! Native Windows shell integration. No scripting engine or installer framework.
use crate::install::{APP, LAUNCHER, Layout};
use std::ffi::{OsStr, OsString, c_void};
use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0},
    System::{
        Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegCreateKeyExW,
            RegDeleteTreeW, RegSetValueExW,
        },
        SystemInformation::GetSystemDirectoryW,
        Threading::{
            CREATE_NO_WINDOW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            QueryFullProcessImageNameW, WaitForSingleObject,
        },
    },
    UI::{
        Shell::{FOLDERID_LocalAppData, FOLDERID_Programs, SHGetKnownFolderPath},
        WindowsAndMessaging::{
            EnumWindows, GetWindowThreadProcessId, IDYES, IsIconic, IsWindowVisible, MB_ICONERROR,
            MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_YESNO, MessageBoxW, SW_RESTORE,
            SetForegroundWindow, ShowWindow,
        },
    },
};
use windows_sys::core::GUID;

type Result<T> = std::result::Result<T, String>;
const UNINSTALL_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SpencerMacroUtilities";
const TITLE: &str = "Spencer Macro Utilities";

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

fn status(code: i32, label: &str) -> Result<()> {
    if code < 0 { Err(format!("{label}: HRESULT {code:#010x}")) } else { Ok(()) }
}

fn known_folder(id: &GUID) -> Result<PathBuf> {
    let mut raw = null_mut();
    // SAFETY: the API returns a COM-allocated, NUL-terminated UTF-16 buffer.
    unsafe {
        status(SHGetKnownFolderPath(id, 0, null_mut(), &raw mut raw), "Resolve Windows folder")?;
        if raw.is_null() {
            return Err("Windows returned an empty known folder.".to_owned());
        }
        let mut len = 0;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let path = PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(raw, len)));
        CoTaskMemFree(raw.cast());
        Ok(path)
    }
}

pub fn local_app_data() -> Result<PathBuf> {
    known_folder(&FOLDERID_LocalAppData)
}

fn shortcut_path() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_Programs)?.join("Spencer Macro Utilities.lnk"))
}

fn dialog(text: &str, flags: u32) -> bool {
    // SAFETY: all wide buffers are NUL-terminated and remain live for the call.
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(&*smu_core::display_diagnostic(text)).as_ptr(),
            wide(TITLE).as_ptr(),
            flags,
        ) == IDYES
    }
}

pub fn message(text: &str, error: bool) {
    let _ = dialog(text, MB_OK | if error { MB_ICONERROR } else { MB_ICONWARNING });
}

pub fn confirm_newer(opened: &str, installed: &str) -> bool {
    dialog(
        &format!(
            "You opened SMU {opened}, but {installed} is already installed.\n\nOpen the newer version instead?"
        ),
        MB_YESNO | MB_ICONWARNING,
    )
}
pub fn confirm_uninstall() -> bool {
    dialog(
        "Uninstall Spencer Macro Utilities? Your profiles and scripts will be preserved.",
        MB_YESNO | MB_ICONQUESTION,
    )
}

// The Windows SDK defines these two COM interfaces. windows-sys exposes the
// creation functions but not their vtables; declare the ABI slots used here.
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
const IID_SHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
const IID_PERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: constructed only after a successful CoInitializeEx.
        unsafe { CoUninitialize() }
    }
}

struct ComPtr(*mut c_void);
impl ComPtr {
    // SAFETY: index must designate the declared interface's method.
    unsafe fn slot(&self, index: usize) -> *const c_void {
        unsafe { *(*self.0.cast::<*const *const c_void>()).add(index) }
    }
    fn set_string(&self, slot: usize, value: &OsStr) -> Result<()> {
        // SAFETY: caller uses IShellLinkW SetPath/SetWorkingDirectory/SetDescription,
        // which all have this exact signature.
        let method: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 =
            unsafe { std::mem::transmute(self.slot(slot)) };
        status(unsafe { method(self.0, wide(value).as_ptr()) }, "Configure Start Menu shortcut")
    }
    fn persist(&self) -> Result<Self> {
        // SAFETY: slot zero is IUnknown::QueryInterface for every COM object.
        let query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(self.slot(0)) };
        let mut file = null_mut();
        status(
            unsafe { query(self.0, &IID_PERSIST_FILE, &raw mut file) },
            "Get shortcut persistence interface",
        )?;
        if file.is_null() {
            return Err("COM returned an empty persistence interface.".to_owned());
        }
        Ok(Self(file))
    }
    fn save(&self, path: &Path) -> Result<()> {
        // SAFETY: slot six of IPersistFile is Save(LPCOLESTR, BOOL).
        let save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32 =
            unsafe { std::mem::transmute(self.slot(6)) };
        status(unsafe { save(self.0, wide(path).as_ptr(), 1) }, "Save Start Menu shortcut")
    }
}
impl Drop for ComPtr {
    fn drop(&mut self) {
        // SAFETY: slot two of IUnknown is Release; this wrapper owns one reference.
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            unsafe { std::mem::transmute(self.slot(2)) };
        unsafe {
            release(self.0);
        }
    }
}

fn create_shortcut(path: &Path, app: &Path, working: &Path) -> Result<()> {
    // SAFETY: this thread initializes and releases its own COM apartment.
    status(
        unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED.cast_unsigned()) },
        "Initialize Windows shell",
    )?;
    let _apartment = Apartment;
    let mut raw = null_mut();
    // SAFETY: CLSID/IID identify the documented ShellLink implementation.
    status(
        unsafe {
            CoCreateInstance(
                &CLSID_SHELL_LINK,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_SHELL_LINK_W,
                &raw mut raw,
            )
        },
        "Create Windows shortcut",
    )?;
    if raw.is_null() {
        return Err("COM returned an empty shortcut interface.".to_owned());
    }
    let link = ComPtr(raw);
    link.set_string(20, app.as_os_str())?;
    link.set_string(9, working.as_os_str())?;
    link.set_string(7, OsStr::new(TITLE))?;
    link.persist()?.save(path)
}

struct RegistryKey(HKEY);
impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the handle from RegCreateKeyExW.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
fn registry_result(code: u32, label: &str) -> Result<()> {
    if code == 0 { Ok(()) } else { Err(format!("{label}: Windows error {code}")) }
}
fn register_key(key: &str, layout: &Layout, version: &str) -> Result<()> {
    let mut raw = null_mut();
    // SAFETY: registry path and output handle are valid for this synchronous call.
    registry_result(
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(key).as_ptr(),
                0,
                null(),
                0,
                KEY_SET_VALUE,
                null(),
                &raw mut raw,
                null_mut(),
            )
        },
        "Register SMU in Installed Apps",
    )?;
    let handle = RegistryKey(raw);
    let mut uninstall = OsString::from("\"");
    uninstall.push(layout.root.join(LAUNCHER));
    uninstall.push("\" --uninstall");
    let mut icon = OsString::from("\"");
    icon.push(layout.runtime.join(APP));
    icon.push("\",0");
    for (name, value) in [
        ("DisplayName", OsString::from(TITLE)),
        ("DisplayVersion", OsString::from(version)),
        ("Publisher", OsString::from("Spencer's Open Source Macro Industries")),
        ("InstallLocation", layout.root.as_os_str().to_owned()),
        ("DisplayIcon", icon),
        ("UninstallString", uninstall),
        ("URLInfoAbout", OsString::from("https://github.com/Spencer0187/Spencer-Macro-Utilities")),
    ] {
        let data = wide(value);
        let bytes = u32::try_from(data.len() * 2).map_err(|_| "Registry value too large.")?;
        // SAFETY: data is a NUL-terminated UTF-16 string of the specified length.
        registry_result(
            unsafe {
                RegSetValueExW(
                    handle.0,
                    wide(name).as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast(),
                    bytes,
                )
            },
            "Write installed-app registration",
        )?;
    }
    Ok(())
}

pub fn register(layout: &Layout, version: &str) -> Result<()> {
    create_shortcut(&shortcut_path()?, &layout.runtime.join(APP), &layout.runtime)?;
    register_key(UNINSTALL_KEY, layout, version)
}

fn unregister_key(key: &str) -> Result<()> {
    // SAFETY: the subkey is NUL-terminated and the predefined HKCU handle is valid.
    let result = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(key).as_ptr()) };
    if result == 2 { Ok(()) } else { registry_result(result, "Remove installed-app registration") }
}
pub fn unregister() -> Result<()> {
    let path = shortcut_path()?;
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Remove Start Menu shortcut: {e}")),
    }
    unregister_key(UNINSTALL_KEY)
}

pub fn focus_running(app: &Path) {
    let Ok(target) = app.canonicalize() else {
        return;
    };
    // SAFETY: EnumWindows is synchronous. The callback reads this live target
    // and matches windows by exact process executable, never by title.
    unsafe {
        EnumWindows(Some(focus_window), std::ptr::from_ref(&target) as LPARAM);
    }
}

unsafe extern "system" fn focus_window(window: HWND, context: LPARAM) -> i32 {
    // SAFETY: context points to the PathBuf supplied by focus_running for the
    // duration of synchronous enumeration.
    let target = unsafe { &*(context as *const PathBuf) };
    if unsafe { IsWindowVisible(window) } == 0 {
        return 1;
    }
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(window, &raw mut pid);
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return 1;
    }
    let mut path = vec![0u16; 32768];
    let mut len = u32::try_from(path.len()).unwrap_or_default();
    let queried =
        unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &raw mut len) };
    unsafe {
        CloseHandle(process);
    }
    if queried == 0 || len as usize > path.len() {
        return 1;
    }
    let image = PathBuf::from(OsString::from_wide(&path[..len as usize]));
    if image.canonicalize().as_ref().ok() != Some(target) {
        return 1;
    }
    if unsafe { IsIconic(window) } != 0 {
        unsafe {
            ShowWindow(window, SW_RESTORE);
        }
    }
    unsafe {
        SetForegroundWindow(window);
    }
    0
}

fn system_exe(name: &str) -> Result<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    // SAFETY: buffer is writable for its advertised size.
    let count = unsafe {
        GetSystemDirectoryW(buffer.as_mut_ptr(), u32::try_from(buffer.len()).unwrap_or_default())
    } as usize;
    if count == 0 || count >= buffer.len() {
        return Err("Could not locate Windows system directory.".to_owned());
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..count])).join(name))
}

pub fn detach_uninstaller(current: &Path, creation: u64) -> Result<()> {
    let base = local_app_data()?.join("Temp");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let directory = base.join(format!(
        "smu-uninstall-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos()
    ));
    fs::create_dir(&directory).map_err(|e| e.to_string())?;
    let copy = directory.join(LAUNCHER);
    fs::copy(current, &copy).map_err(|e| e.to_string())?;
    Command::new(&copy)
        .arg("--uninstall-detached")
        .arg(std::process::id().to_string())
        .arg(creation.to_string())
        .arg("--quiet")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn wait_for_exit(pid: u32) -> Result<()> {
    // SAFETY: only SYNCHRONIZE access is requested; no process is terminated.
    let process: HANDLE = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(87) {
            return Ok(());
        }
        return Err(format!("Wait for original uninstaller: {error}"));
    }
    let result = unsafe { WaitForSingleObject(process, 20_000) };
    unsafe {
        CloseHandle(process);
    }
    if result == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err("Original uninstaller did not exit.".to_owned())
    }
}

pub fn is_detached(current: &Path) -> bool {
    let Some(directory) = current.parent() else {
        return false;
    };
    let Ok(base) = local_app_data().map(|path| path.join("Temp")) else {
        return false;
    };
    directory.parent() == Some(base.as_path())
        && directory.file_name().is_some_and(|n| n.to_string_lossy().starts_with("smu-uninstall-"))
        && current.file_name() == Some(OsStr::new(LAUNCHER))
}

pub fn cleanup_detached(current: &Path) {
    if !is_detached(current) {
        return;
    }
    let Some(directory) = current.parent() else {
        return;
    };
    let Ok(cmd) = system_exe("cmd.exe") else {
        return;
    };
    let Ok(ping) = system_exe("ping.exe") else {
        return;
    };
    let _ = Command::new(cmd)
        .args(["/D", "/Q", "/E:ON", "/V:OFF", "/C"])
        .raw_arg(r#"for /L %i in (1,1,20) do @(del /F /Q "%SMU_CLEANUP_EXE%" >NUL 2>&1 & rd /Q "%SMU_CLEANUP_DIR%" >NUL 2>&1 & if not exist "%SMU_CLEANUP_DIR%" exit /B 0 & "%SMU_CLEANUP_DELAY%" -n 2 127.0.0.1 >NUL)"#)
        .env("SMU_CLEANUP_EXE", current).env("SMU_CLEANUP_DIR", directory).env("SMU_CLEANUP_DELAY", ping)
        .creation_flags(CREATE_NO_WINDOW).spawn();
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;
    #[test]
    fn native_shell_link_and_registry_registration() {
        let dir =
            std::env::temp_dir().join(format!("smu-launcher-shell-test-{}", std::process::id()));
        fs::create_dir(&dir).expect("test directory");
        let layout = Layout::new(&dir);
        let link = dir.join("SMU test.lnk");
        let exe = std::env::current_exe().expect("test exe");
        create_shortcut(&link, &exe, &dir).expect("native ShellLink");
        assert!(link.metadata().expect("shortcut metadata").len() > 76);
        let key = format!(r"Software\SMU.Launcher.Test.{}", std::process::id());
        register_key(&key, &layout, "3.4.0").expect("write isolated test registration");
        unregister_key(&key).expect("remove test registration");
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
