use crate::{
    ProcessControl, ProcessDiscovery, ProcessForeground, ProcessRecord, newest_windows_process,
    windows_process_name_matches,
};
use std::{
    collections::HashMap,
    io,
    mem::size_of,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, RECT,
        STATUS_PROCESS_IS_TERMINATING, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        LibraryLoader::{GetModuleHandleA, GetProcAddress},
        Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SUSPEND_RESUME, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        },
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GetForegroundWindow, GetWindow, GetWindowRect,
        GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsWindowVisible, SW_RESTORE,
        SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetWindowPos, ShowWindow,
    },
};

#[derive(Clone, Debug, Eq, PartialEq)]
struct NativeProcessRow {
    pid: u32,
    parent_pid: Option<u32>,
    executable_name: String,
}

#[derive(Debug)]
struct OwnedHandle(HANDLE);

// SAFETY: a Win32 kernel handle is process-wide, not thread-affine. The
// wrapper owns it exclusively, closes it once, and never dereferences it.
unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    fn from_snapshot(handle: HANDLE) -> Option<Self> {
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(Self(handle))
    }

    fn from_process(handle: HANDLE) -> Option<Self> {
        (!handle.is_null()).then_some(Self(handle))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this wrapper and is closed exactly once here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn executable_name(entry: &PROCESSENTRY32W) -> String {
    let length = entry
        .szExeFile
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(entry.szExeFile.len());
    String::from_utf16_lossy(&entry.szExeFile[..length])
}

fn process_rows() -> Vec<NativeProcessRow> {
    // SAFETY: Toolhelp takes plain values and returns an owned snapshot handle on success.
    let Some(snapshot) =
        OwnedHandle::from_snapshot(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
    else {
        return Vec::new();
    };

    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or_default(),
        ..PROCESSENTRY32W::default()
    };
    // SAFETY: `entry` points to writable storage with the required `dwSize` initialized.
    if unsafe { Process32FirstW(snapshot.0, &raw mut entry) } == 0 {
        return Vec::new();
    }

    let mut rows = Vec::new();
    loop {
        rows.push(NativeProcessRow {
            pid: entry.th32ProcessID,
            parent_pid: (entry.th32ParentProcessID != 0).then_some(entry.th32ParentProcessID),
            executable_name: executable_name(&entry),
        });
        // SAFETY: `entry` remains valid writable storage for the same Toolhelp snapshot.
        if unsafe { Process32NextW(snapshot.0, &raw mut entry) } == 0 {
            break;
        }
    }
    rows
}

fn open_process(pid: u32, access: u32) -> Option<OwnedHandle> {
    // SAFETY: `OpenProcess` does not retain caller memory; the returned handle is wrapped immediately.
    OwnedHandle::from_process(unsafe { OpenProcess(access, 0, pid) })
}

fn process_creation_time(pid: u32) -> Option<u64> {
    let process = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all FILETIME pointers are valid writable values for the lifetime of the call.
    if unsafe {
        GetProcessTimes(process.0, &raw mut creation, &raw mut exit, &raw mut kernel, &raw mut user)
    } == 0
    {
        return None;
    }
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowsWindowRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowsWindowHandle(HWND);

impl WindowsWindowHandle {
    const fn raw(self) -> HWND {
        self.0
    }

    #[must_use]
    pub fn rect(self) -> Option<WindowsWindowRect> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is valid writable storage and the HWND is only passed back to Win32.
        (unsafe { GetWindowRect(self.raw(), &raw mut rect) } != 0).then_some(WindowsWindowRect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        })
    }

    pub fn show_restore(self) {
        // SAFETY: ShowWindow retains no Rust references; the handle came from Win32 enumeration.
        unsafe {
            let _ = ShowWindow(self.raw(), SW_RESTORE);
        }
    }

    pub fn set_topmost(self, active: bool) {
        let insert_after = if active { HWND_TOPMOST } else { HWND_NOTOPMOST };
        // SAFETY: this changes only z-order; no caller memory is retained.
        unsafe {
            let _ = SetWindowPos(self.raw(), insert_after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        }
    }

    pub fn set_foreground(self) {
        // SAFETY: SetForegroundWindow retains no Rust references.
        unsafe {
            let _ = SetForegroundWindow(self.raw());
        }
    }
}

#[derive(Debug)]
struct ProcessWindowSearchContext {
    pids: *const u32,
    pid_count: usize,
    window: HWND,
    creation_time: u64,
    found_any: bool,
}

unsafe extern "system" fn find_newest_process_window_callback(hwnd: HWND, lparam: LPARAM) -> i32 {
    if unsafe { IsWindowVisible(hwnd) } == 0 || !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null() {
        return 1;
    }
    // SAFETY: `lparam` points at the stack context owned by `find_newest_process_window` for the
    // synchronous duration of EnumWindows.
    let context = unsafe { &mut *(lparam as *mut ProcessWindowSearchContext) };
    // SAFETY: the pointer/length pair originates from the live `pids` slice and remains valid until
    // EnumWindows returns.
    let pids = unsafe { std::slice::from_raw_parts(context.pids, context.pid_count) };
    let mut window_pid = 0_u32;
    // SAFETY: `window_pid` is valid writable storage for the duration of the call.
    unsafe {
        GetWindowThreadProcessId(hwnd, &raw mut window_pid);
    }
    if !pids.contains(&window_pid) {
        return 1;
    }
    let Some(creation_time) = process_creation_time(window_pid) else {
        return 1;
    };
    if !context.found_any || creation_time > context.creation_time {
        context.window = hwnd;
        context.creation_time = creation_time;
        context.found_any = true;
    }
    1
}

#[must_use]
pub fn find_newest_process_window(pids: &[u32]) -> Option<WindowsWindowHandle> {
    if pids.is_empty() {
        return None;
    }
    let mut context = ProcessWindowSearchContext {
        pids: pids.as_ptr(),
        pid_count: pids.len(),
        window: std::ptr::null_mut(),
        creation_time: 0,
        found_any: false,
    };
    // SAFETY: EnumWindows invokes the callback synchronously while `context` and `pids` remain live.
    unsafe {
        let _ =
            EnumWindows(Some(find_newest_process_window_callback), (&raw mut context) as LPARAM);
    }
    context.found_any.then_some(WindowsWindowHandle(context.window))
}

#[must_use]
pub fn foreground_window() -> Option<WindowsWindowHandle> {
    // SAFETY: GetForegroundWindow has no pointer arguments and retains no memory.
    let window = unsafe { GetForegroundWindow() };
    (!window.is_null()).then_some(WindowsWindowHandle(window))
}

type NtProcessFn = unsafe extern "system" fn(HANDLE) -> i32;

fn load_nt_process_fn(name: &'static [u8]) -> Option<NtProcessFn> {
    // SAFETY: both strings are static NUL-terminated byte strings and Windows owns the module handle.
    let module = unsafe { GetModuleHandleA(c"ntdll.dll".as_ptr().cast()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `name` is a static NUL-terminated export name.
    let generic = unsafe { GetProcAddress(module, name.as_ptr()) }?;
    // SAFETY: NtSuspendProcess/NtResumeProcess have the documented one-HANDLE NTSTATUS signature.
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, NtProcessFn>(generic)
    })
}

fn suspend_process_fn() -> Option<NtProcessFn> {
    static FUNCTION: OnceLock<Option<NtProcessFn>> = OnceLock::new();
    *FUNCTION.get_or_init(|| load_nt_process_fn(b"NtSuspendProcess\0"))
}

fn resume_process_fn() -> Option<NtProcessFn> {
    static FUNCTION: OnceLock<Option<NtProcessFn>> = OnceLock::new();
    *FUNCTION.get_or_init(|| load_nt_process_fn(b"NtResumeProcess\0"))
}

fn resume_owned_process(process: &OwnedHandle) -> bool {
    // SAFETY: the handle was opened with PROCESS_SYNCHRONIZE and is still owned.
    if unsafe { WaitForSingleObject(process.0, 0) } == WAIT_OBJECT_0 {
        return true;
    }
    let Some(function) = resume_process_fn() else {
        return false;
    };
    // SAFETY: the retained handle identifies the original process, even if
    // its PID has since been reused; the function has the matching ABI.
    let status = unsafe { function(process.0) };
    status >= 0 || status == STATUS_PROCESS_IS_TERMINATING
}

#[derive(Debug, Default)]
struct SuspensionRegistry {
    frozen: HashMap<u32, OwnedHandle>,
}

impl Drop for SuspensionRegistry {
    fn drop(&mut self) {
        // Best-effort fallback when the last backend reference is dropped.
        self.frozen.retain(|_, process| !resume_owned_process(process));
    }
}

// All Windows controllers share the same ToolHelp process table. Each still applies its own
// selector, but a hundred independent scans per second are never necessary at idle.
const WINDOWS_PROCESS_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
struct WindowsProcessCache {
    refreshed_at: Option<Instant>,
    rows: Arc<Vec<NativeProcessRow>>,
}

#[derive(Clone, Debug, Default)]
pub struct WindowsProcessBackend {
    cache: Arc<Mutex<WindowsProcessCache>>,
    suspension: Arc<Mutex<SuspensionRegistry>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl WindowsProcessBackend {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Release all owned process suspensions after the macro workers stop.
    /// Failed releases remain tracked for subsequent retry or final cleanup.
    #[must_use]
    pub fn resume_all_tracked(&self) -> Vec<u32> {
        let mut state = lock(&self.suspension);
        state.frozen.retain(|_, process| !resume_owned_process(process));
        let mut unresolved: Vec<_> = state.frozen.keys().copied().collect();
        drop(state);
        unresolved.sort_unstable();
        unresolved
    }

    fn cached_rows(&self) -> Arc<Vec<NativeProcessRow>> {
        let mut cache = lock(&self.cache);
        let now = Instant::now();
        if cache
            .refreshed_at
            .is_some_and(|checked| now.duration_since(checked) < WINDOWS_PROCESS_REFRESH_INTERVAL)
        {
            return Arc::clone(&cache.rows);
        }
        cache.rows = Arc::new(process_rows());
        cache.refreshed_at = Some(Instant::now());
        Arc::clone(&cache.rows)
    }
}

impl ProcessDiscovery for WindowsProcessBackend {
    fn snapshot(&self) -> io::Result<Vec<ProcessRecord>> {
        Ok(self
            .cached_rows()
            .iter()
            .map(|row| ProcessRecord {
                pid: row.pid,
                parent_pid: row.parent_pid,
                command_name: Some(row.executable_name.clone()),
                rosemary_player: false,
                executable_name: Some(row.executable_name.clone()),
            })
            .collect())
    }

    fn find_process(&self, selector: &str) -> io::Result<Option<u32>> {
        self.find_main_process(selector)
    }

    fn find_all_processes(&self, selector: &str) -> io::Result<Vec<u32>> {
        Ok(self
            .cached_rows()
            .iter()
            .filter(|row| windows_process_name_matches(&row.executable_name, selector))
            .map(|row| row.pid)
            .collect())
    }

    fn find_main_process(&self, selector: &str) -> io::Result<Option<u32>> {
        let candidates = self
            .cached_rows()
            .iter()
            .filter(|row| windows_process_name_matches(&row.executable_name, selector))
            .filter_map(|row| process_creation_time(row.pid).map(|creation| (row.pid, creation)))
            .collect::<Vec<_>>();
        Ok(newest_windows_process(&candidates))
    }
}

impl ProcessControl for WindowsProcessBackend {
    fn suspend(&self, pid: u32) -> bool {
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        let Some(function) = suspend_process_fn() else {
            return false;
        };
        let mut state = lock(&self.suspension);
        if let Some(process) = state.frozen.get(&pid) {
            // SAFETY: the owned process handle includes synchronization rights.
            match unsafe { WaitForSingleObject(process.0, 0) } {
                // NtSuspendProcess increments per-thread suspension counts.
                // Do not increment them again for a duplicate request.
                WAIT_TIMEOUT => return true,
                WAIT_OBJECT_0 => {
                    state.frozen.remove(&pid);
                }
                _ => return false,
            }
        }
        let Some(process) = open_process(
            pid,
            PROCESS_SUSPEND_RESUME | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
        ) else {
            return false;
        };
        // SAFETY: the live process handle and loaded function have the required ABI.
        if unsafe { function(process.0) } < 0 {
            return false;
        }
        state.frozen.insert(pid, process);
        true
    }

    fn resume(&self, pid: u32) -> bool {
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        let mut state = lock(&self.suspension);
        let Some(process) = state.frozen.get(&pid) else {
            // No suspension owned by this backend: do not change another
            // program's suspend count or open an unrelated reused PID.
            return true;
        };
        if !resume_owned_process(process) {
            return false;
        }
        state.frozen.remove(&pid);
        true
    }
}

impl ProcessForeground for WindowsProcessBackend {
    fn is_foreground_process(&self, pid: u32) -> bool {
        // SAFETY: `GetForegroundWindow` has no caller-owned pointer arguments.
        let window = unsafe { GetForegroundWindow() };
        if window.is_null() {
            return false;
        }
        let mut foreground_pid = 0_u32;
        // SAFETY: `foreground_pid` is valid writable storage for the duration of the call.
        unsafe {
            GetWindowThreadProcessId(window, &raw mut foreground_pid);
        }
        foreground_pid == pid
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cloned_windows_backend_reuses_process_table_until_refresh_due() {
        let backend = WindowsProcessBackend::new();
        let clone = backend.clone();
        let first = backend.cached_rows();
        let reused = clone.cached_rows();
        assert!(Arc::ptr_eq(&first, &reused));
        assert!(!first.is_empty());

        let mut cache = lock(&backend.cache);
        cache.refreshed_at =
            Instant::now().checked_sub(WINDOWS_PROCESS_REFRESH_INTERVAL + Duration::from_secs(1));
        drop(cache);
        let refreshed = clone.cached_rows();
        assert!(!Arc::ptr_eq(&first, &refreshed));
    }
}

#[cfg(test)]
mod suspension_tests {
    #![allow(clippy::expect_used)]
    use super::*;
    use std::{
        fs,
        io::Write,
        path::PathBuf,
        process::{Child, Command, Stdio},
    };

    const HEARTBEAT_ENV: &str = "SMU_WINDOWS_PROCESS_TEST_HEARTBEAT";

    #[test]
    fn heartbeat_child() {
        let Some(path) = std::env::var_os(HEARTBEAT_ENV) else {
            return;
        };
        let mut file = fs::File::create(path).expect("create child heartbeat");
        // Bounded lifetime even if the parent crashes.
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(120) {
            file.write_all(&[1]).expect("write heartbeat");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    struct HeartbeatChild {
        child: Child,
        path: PathBuf,
    }

    impl HeartbeatChild {
        fn spawn() -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("smu-heartbeat-{}-{unique}", std::process::id()));
            let child = Command::new(std::env::current_exe().expect("test executable"))
                .args(["--exact", "windows::suspension_tests::heartbeat_child", "--nocapture"])
                .env(HEARTBEAT_ENV, &path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn child test");
            let result = Self { child, path };
            result.wait_for_progress(0);
            result
        }

        fn progress(&self) -> u64 {
            fs::File::open(&self.path).and_then(|file| file.metadata()).map_or(0, |info| info.len())
        }

        fn wait_for_progress(&self, before: u64) {
            let start = Instant::now();
            while self.progress() <= before {
                assert!(start.elapsed() < Duration::from_secs(5), "heartbeat did not resume");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn assert_stopped(&self) {
            // Allow an already-dispatched write to complete, then check stability.
            std::thread::sleep(Duration::from_millis(20));
            let before = self.progress();
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(self.progress(), before, "heartbeat advanced while suspended");
        }
    }

    impl Drop for HeartbeatChild {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_file(&self.path);
        }
    }

    fn report_latency(label: &str, samples: &mut [Duration]) {
        samples.sort_unstable();
        let n = samples.len();
        eprintln!(
            "{label}: n={n} p50={:?} p95={:?} p99={:?} max={:?}",
            samples[(n - 1) / 2],
            samples[(n - 1) * 95 / 100],
            samples[(n - 1) * 99 / 100],
            samples[n - 1]
        );
    }

    #[test]
    fn native_suspend_resume_stress_and_duplicate_ownership() {
        let mut a = HeartbeatChild::spawn();
        let b = HeartbeatChild::spawn();
        let backend = WindowsProcessBackend::new();
        let clone = backend.clone();
        assert!(!backend.suspend(0));
        assert!(!backend.suspend(std::process::id()));
        let mut stop_samples = Vec::new();
        let mut resume_samples = Vec::new();
        for _ in 0..100 {
            let before = Instant::now();
            assert!(backend.suspend(a.child.id()));
            stop_samples.push(before.elapsed());
            assert!(clone.suspend(a.child.id()));
            assert!(backend.suspend(b.child.id()));
            a.assert_stopped();
            b.assert_stopped();
            let progress = a.progress();
            let before = Instant::now();
            assert!(clone.resume(a.child.id()));
            resume_samples.push(before.elapsed());
            assert!(backend.resume(a.child.id()));
            a.wait_for_progress(progress);
            b.assert_stopped();
            let progress = b.progress();
            assert!(backend.resume(b.child.id()));
            b.wait_for_progress(progress);
        }
        report_latency("Windows suspend call", &mut stop_samples);
        report_latency("Windows resume call", &mut resume_samples);
        assert!(backend.suspend(a.child.id()));
        a.child.kill().expect("terminate suspended test child");
        a.child.wait().expect("reap test child");
        assert!(backend.resume(a.child.id()));
        assert_eq!(backend.resume_all_tracked(), [] as [u32; 0]);
    }
}
