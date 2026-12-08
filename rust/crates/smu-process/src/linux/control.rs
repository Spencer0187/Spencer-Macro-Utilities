use super::ProcDiscovery;
use crate::ProcessControl;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

const FREEZE_GROUP_NAME: &str = "smu_freeze";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ProcessIdentity {
    pid: u32,
    start_ticks: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FreezeMethod {
    Signal,
    Cgroup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FrozenMember {
    identity: ProcessIdentity,
    method: FreezeMethod,
}

#[derive(Debug, Default)]
struct MemberOwnership {
    owners: usize,
    method: Option<FreezeMethod>,
}

type SharedMember = Arc<Mutex<MemberOwnership>>;

#[derive(Debug)]
struct OwnedMember {
    identity: ProcessIdentity,
    shared: SharedMember,
}

#[derive(Debug, Default)]
struct FrozenTreeState {
    root_identity: Option<ProcessIdentity>,
    members: Vec<OwnedMember>,
}

type FrozenTree = Arc<Mutex<FrozenTreeState>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn freeze_group_name(pid: u32) -> String {
    format!("{FREEZE_GROUP_NAME}-{pid}")
}
const HELPER_TIMEOUT: Duration = Duration::from_secs(2);
const HELPER_RESPONSE_LIMIT: u64 = 1024;

trait SignalSender: Send + Sync {
    fn send(&self, pid: u32, signal: i32) -> Result<(), i32>;
}

#[derive(Debug, Default)]
struct LibcSignalSender;

impl SignalSender for LibcSignalSender {
    fn send(&self, pid: u32, signal: i32) -> Result<(), i32> {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return Err(libc::EINVAL);
        };
        // SAFETY: `kill` does not retain pointers; `pid` and `signal` are plain integer values.
        let result = unsafe { libc::kill(pid, signal) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
        }
    }
}

/// Client used when ptrace makes SIGSTOP unreliable and cgroup writes require elevation.
pub trait FreezeHelperClient: Send + Sync {
    fn is_available(&self) -> bool;
    fn set_suspended(&self, pid: u32, suspended: bool) -> bool;
}

/// UI/application-owned authorization gate for starting the temporary privileged helper.
pub trait FreezeHelperAuthorization: Send + Sync {
    fn wait_until_authorized(&self) -> bool;
}

#[derive(Debug, Default)]
struct DenyFreezeHelperAuthorization;

impl FreezeHelperAuthorization for DenyFreezeHelperAuthorization {
    fn wait_until_authorized(&self) -> bool {
        false
    }
}

/// Client for the existing root `processhelper` Unix-socket protocol.
#[derive(Clone, Debug)]
pub struct UnixFreezeHelper {
    socket_path: PathBuf,
}

impl Default for UnixFreezeHelper {
    fn default() -> Self {
        // SAFETY: `getuid` has no preconditions and does not access caller-owned memory.
        let uid = unsafe { libc::getuid() };
        Self::new(format!("/tmp/smu-processhelper-{uid}.sock"))
    }
}

impl UnixFreezeHelper {
    #[must_use]
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self { socket_path: socket_path.into() }
    }

    fn root_peer(stream: &UnixStream) -> bool {
        let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let Ok(mut length) = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()) else {
            return false;
        };
        // SAFETY: `credentials` and `length` are valid writable objects for the duration of the
        // call; the socket fd is borrowed from a live `UnixStream`.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                std::ptr::addr_of_mut!(credentials).cast(),
                std::ptr::addr_of_mut!(length),
            )
        };
        result == 0
            && usize::try_from(length).ok() == Some(std::mem::size_of::<libc::ucred>())
            && credentials.uid == 0
    }

    fn command(&self, command: &str) -> Option<String> {
        let mut stream = UnixStream::connect(&self.socket_path).ok()?;
        stream.set_read_timeout(Some(HELPER_TIMEOUT)).ok()?;
        stream.set_write_timeout(Some(HELPER_TIMEOUT)).ok()?;
        if !Self::root_peer(&stream) {
            return None;
        }
        stream.write_all(command.as_bytes()).ok()?;
        stream.write_all(b"\n").ok()?;
        stream.flush().ok()?;

        let mut response = String::new();
        BufReader::new(stream).take(HELPER_RESPONSE_LIMIT).read_line(&mut response).ok()?;
        let response = response.trim_end_matches(['\r', '\n']);
        (!response.is_empty()).then(|| response.to_owned())
    }
}

impl FreezeHelperClient for UnixFreezeHelper {
    fn is_available(&self) -> bool {
        self.command("ping").as_deref() == Some("PONG")
    }

    fn set_suspended(&self, pid: u32, suspended: bool) -> bool {
        let state = i32::from(suspended);
        self.command(&format!("freeze-isolated {pid} {state}")).as_deref() == Some("OK")
    }
}

/// Linux process suspension backend matching the current C++ proc/cgroup strategy.
pub struct ProcCgroupProcessControl {
    proc_root: PathBuf,
    cgroup_root: PathBuf,
    signal_sender: Arc<dyn SignalSender>,
    helper: Arc<dyn FreezeHelperClient>,
    authorization: Arc<dyn FreezeHelperAuthorization>,
    frozen_trees: Mutex<HashMap<u32, FrozenTree>>,
    shared_members: Mutex<HashMap<ProcessIdentity, Weak<Mutex<MemberOwnership>>>>,
}

impl fmt::Debug for ProcCgroupProcessControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcCgroupProcessControl")
            .field("proc_root", &self.proc_root)
            .field("cgroup_root", &self.cgroup_root)
            .finish_non_exhaustive()
    }
}

impl Default for ProcCgroupProcessControl {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            signal_sender: Arc::new(LibcSignalSender),
            helper: Arc::new(UnixFreezeHelper::default()),
            authorization: Arc::new(DenyFreezeHelperAuthorization),
            frozen_trees: Mutex::default(),
            shared_members: Mutex::default(),
        }
    }
}

impl ProcCgroupProcessControl {
    #[must_use]
    pub fn new(proc_root: impl Into<PathBuf>, cgroup_root: impl Into<PathBuf>) -> Self {
        Self { proc_root: proc_root.into(), cgroup_root: cgroup_root.into(), ..Self::default() }
    }

    #[must_use]
    pub fn with_helper(
        mut self,
        helper: Arc<dyn FreezeHelperClient>,
        authorization: Arc<dyn FreezeHelperAuthorization>,
    ) -> Self {
        self.helper = helper;
        self.authorization = authorization;
        self
    }

    fn process_exists(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        match self.signal_sender.send(pid, 0) {
            Ok(()) => true,
            Err(error) => error == libc::EPERM,
        }
    }

    fn tracer_pid(&self, pid: u32) -> Option<u32> {
        let contents =
            fs::read_to_string(self.proc_root.join(pid.to_string()).join("status")).ok()?;
        contents.lines().find_map(|line| {
            let value = line.strip_prefix("TracerPid:")?.trim();
            value.parse::<u32>().ok()
        })
    }

    fn is_ptraced(&self, pid: u32) -> bool {
        self.tracer_pid(pid).is_some_and(|tracer| tracer != 0)
    }

    fn cgroup_v2_available(&self) -> bool {
        self.cgroup_root.join("cgroup.controllers").exists()
    }

    fn cgroup_path(&self, pid: u32) -> Option<PathBuf> {
        let contents =
            fs::read_to_string(self.proc_root.join(pid.to_string()).join("cgroup")).ok()?;
        let relative = contents.lines().find_map(|line| line.strip_prefix("0::/"))?;
        Some(self.cgroup_root.join(relative))
    }

    fn process_tree(&self, root_pid: u32) -> Vec<u32> {
        let discovery = ProcDiscovery::new(&self.proc_root);
        // Verify the selected PID directly: Rosemary's Player threads share one
        // host, so enumerating every process on each freeze is unnecessary.
        if discovery.record_for_pid(root_pid).rosemary_player {
            return vec![root_pid];
        }
        // Suspension only needs parent relationships, not names, exe symlinks,
        // command lines or guest classification for every unrelated PID.
        let Ok(entries) = fs::read_dir(&self.proc_root) else {
            return Vec::new();
        };
        let mut parents = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(super::parse_proc_pid) else {
                continue;
            };
            if let Some(parent) = read_parent_pid(&entry.path().join("stat")) {
                parents.push((pid, parent));
            }
        }
        parents.sort_unstable_by_key(|&(pid, _)| pid);
        process_tree_from_parents(root_pid, &parents)
    }

    fn identity(&self, pid: u32) -> io::Result<Option<ProcessIdentity>> {
        let stat = match fs::read_to_string(self.proc_root.join(pid.to_string()).join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some((_, tail)) = stat.rsplit_once(')') else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid process stat"));
        };
        let mut fields = tail.split_ascii_whitespace();
        if matches!(fields.next(), Some("Z" | "X" | "x")) {
            return Ok(None);
        }
        let start_ticks = fields.nth(18).and_then(|field| field.parse().ok()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing process start time")
        })?;
        Ok(Some(ProcessIdentity { pid, start_ticks }))
    }

    fn cgroup_operation(current: &Path, pid: u32, suspend: bool) -> io::Result<()> {
        let already_child = is_smu_freeze_cgroup(current, pid);
        let (parent, child) = if already_child {
            let parent = current.parent().unwrap_or(current).to_path_buf();
            (parent, current.to_path_buf())
        } else {
            (current.to_path_buf(), current.join(freeze_group_name(pid)))
        };
        if suspend {
            if already_child {
                return fs::write(child.join("cgroup.freeze"), "1");
            }
            // A dedicated group avoids one target's thaw releasing a second target.
            let created = match fs::create_dir(&child) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error),
            };
            let pid_text = pid.to_string();
            if !created
                && fs::read_to_string(child.join("cgroup.procs"))?
                    .split_ascii_whitespace()
                    .any(|member| member != pid_text)
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "freezer contains another process",
                ));
            }
            if !created {
                // A leftover empty freezer might still have freeze=1.
                fs::write(child.join("cgroup.freeze"), "0")?;
            }
            if let Err(error) = fs::write(child.join("cgroup.procs"), &pid_text) {
                if created {
                    let _ = fs::remove_dir(&child);
                }
                return Err(error);
            }
            if let Err(error) = fs::write(child.join("cgroup.freeze"), "1") {
                let _ = fs::write(parent.join("cgroup.procs"), pid.to_string());
                if created {
                    let _ = fs::remove_dir(&child);
                }
                return Err(error);
            }
            return Ok(());
        }

        fs::write(child.join("cgroup.freeze"), "0")?;
        fs::write(parent.join("cgroup.procs"), pid.to_string())?;
        let _ = fs::remove_dir(&child);
        Ok(())
    }

    fn try_helper(&self, pid: u32, suspend: bool) -> bool {
        if self.helper.set_suspended(pid, suspend) {
            return true;
        }
        if self.helper.is_available() || !self.authorization.wait_until_authorized() {
            return false;
        }
        self.helper.set_suspended(pid, suspend)
    }

    fn suspend_one(&self, pid: u32) -> Option<FreezeMethod> {
        if !self.process_exists(pid) {
            return None;
        }
        let ptraced = self.is_ptraced(pid);
        if self.cgroup_v2_available()
            && let Some(cgroup_path) = self.cgroup_path(pid)
        {
            let in_freezer = is_smu_freeze_cgroup(&cgroup_path, pid);
            if in_freezer || ptraced || is_safe_app_cgroup(&cgroup_path) {
                match Self::cgroup_operation(&cgroup_path, pid, true) {
                    Ok(()) => return Some(FreezeMethod::Cgroup),
                    Err(error) => {
                        let raw_error = error.raw_os_error().unwrap_or_default();
                        if should_try_helper(raw_error, ptraced || in_freezer)
                            && self.try_helper(pid, true)
                        {
                            return Some(FreezeMethod::Cgroup);
                        }
                        if in_freezer || ptraced {
                            return None;
                        }
                    }
                }
            }
        }
        if ptraced {
            return None;
        }
        self.signal_sender.send(pid, libc::SIGSTOP).ok().map(|()| FreezeMethod::Signal)
    }

    fn resume_one(&self, member: FrozenMember) -> bool {
        let pid = member.identity.pid;
        match member.method {
            FreezeMethod::Signal => match self.signal_sender.send(pid, libc::SIGCONT) {
                Ok(()) => true,
                Err(error) => error == libc::ESRCH,
            },
            FreezeMethod::Cgroup => {
                let Some(path) = self.cgroup_path(pid) else {
                    // Missing cgroup metadata is not proof that SIGCONT can release this task.
                    return false;
                };
                if !is_smu_freeze_cgroup(&path, pid) {
                    // The process was already moved out of our freezer.
                    return true;
                }
                match Self::cgroup_operation(&path, pid, false) {
                    Ok(()) => true,
                    Err(error) => {
                        let raw_error = error.raw_os_error().unwrap_or_default();
                        // A failed cgroup thaw must never fall back to SIGCONT.
                        should_try_helper(raw_error, true) && self.try_helper(pid, false)
                    }
                }
            }
        }
    }

    /// Last-resort cleanup after all macro and script workers have stopped.
    /// Returns root PIDs with members that could not be released.
    #[must_use]
    pub fn resume_all_tracked(&self) -> Vec<u32> {
        let mut roots: Vec<u32> = lock(&self.frozen_trees).keys().copied().collect();
        roots.sort_unstable();
        for _ in 0..3 {
            roots.retain(|&pid| !self.resume(pid));
            if roots.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        roots
    }

    /// Registry locks are short-lived; only owners of the same process identity
    /// serialize kernel operations. Authorization for one target cannot block
    /// the release of unrelated targets.
    fn member_state(&self, identity: ProcessIdentity) -> SharedMember {
        let mut registry = lock(&self.shared_members);
        registry.retain(|_, member| member.strong_count() != 0);
        if let Some(member) = registry.get(&identity).and_then(Weak::upgrade) {
            return member;
        }
        let member = Arc::new(Mutex::new(MemberOwnership::default()));
        registry.insert(identity, Arc::downgrade(&member));
        member
    }

    fn reassert(&self, identity: ProcessIdentity, method: FreezeMethod) -> bool {
        if !matches!(self.identity(identity.pid), Ok(Some(current)) if current == identity) {
            return false;
        }
        match method {
            // SIGSTOP is idempotent, including after an external SIGCONT.
            FreezeMethod::Signal => self.signal_sender.send(identity.pid, libc::SIGSTOP).is_ok(),
            FreezeMethod::Cgroup => {
                let Some(path) = self.cgroup_path(identity.pid) else {
                    return false;
                };
                let in_freezer = is_smu_freeze_cgroup(&path, identity.pid);
                let ptraced = self.is_ptraced(identity.pid);
                if !in_freezer && !ptraced && !is_safe_app_cgroup(&path) {
                    return false;
                }
                match Self::cgroup_operation(&path, identity.pid, true) {
                    Ok(()) => true,
                    Err(error) => {
                        should_try_helper(
                            error.raw_os_error().unwrap_or_default(),
                            in_freezer || ptraced,
                        ) && self.try_helper(identity.pid, true)
                    }
                }
            }
        }
    }

    fn acquire_member(&self, identity: ProcessIdentity) -> Option<OwnedMember> {
        let shared = self.member_state(identity);
        {
            let mut state = lock(&shared);
            if !matches!(self.identity(identity.pid), Ok(Some(current)) if current == identity) {
                return None;
            }
            if let Some(method) = state.method {
                if !self.reassert(identity, method) {
                    return None;
                }
            } else {
                state.method = Some(self.suspend_one(identity.pid)?);
            }
            state.owners += 1;
        }
        Some(OwnedMember { identity, shared })
    }

    fn release_member(&self, member: &OwnedMember) -> bool {
        let mut state = lock(&member.shared);
        if state.owners > 1 {
            // Another root still owns this exact process generation.
            state.owners -= 1;
            return true;
        }
        let released = match self.identity(member.identity.pid) {
            Ok(Some(current)) if current == member.identity => state.method.is_none_or(|method| {
                self.resume_one(FrozenMember { identity: member.identity, method })
            }),
            Ok(_) => true,
            Err(_) => false,
        };
        if released {
            state.owners = 0;
            state.method = None;
        }
        released
    }

    fn root_state(&self, pid: u32) -> FrozenTree {
        Arc::clone(lock(&self.frozen_trees).entry(pid).or_default())
    }

    fn discard_empty_tree(&self, pid: u32, state: &FrozenTree) {
        // Keep the entry while another operation has already acquired its Arc.
        let mut trees = lock(&self.frozen_trees);
        if Arc::strong_count(state) == 2 {
            trees.remove(&pid);
        }
    }
}

impl ProcessControl for ProcCgroupProcessControl {
    fn suspend(&self, pid: u32) -> bool {
        if pid == 0 || pid == std::process::id() || !self.process_exists(pid) {
            return false;
        }
        let state = self.root_state(pid);
        let mut frozen = lock(&state);
        let Ok(Some(root_identity)) = self.identity(pid) else {
            if frozen.members.is_empty() {
                self.discard_empty_tree(pid, &state);
            }
            return false;
        };
        if !frozen.members.is_empty() {
            // Do not silently transfer an old root's surviving descendants to a reused PID.
            if frozen.root_identity != Some(root_identity) {
                return false;
            }
            let mut success = true;
            frozen.members.retain(|member| match self.identity(member.identity.pid) {
                Ok(Some(current)) if current == member.identity => {
                    let ownership = lock(&member.shared);
                    success &=
                        ownership.method.is_some_and(|method| self.reassert(current, method));
                    true
                }
                Ok(_) => !self.release_member(member),
                Err(_) => {
                    success = false;
                    true
                }
            });
            if !frozen.members.is_empty() {
                return success;
            }
        }
        let tree = self.process_tree(pid);
        if tree.contains(&std::process::id())
            || !matches!(self.identity(pid), Ok(Some(current)) if current == root_identity)
        {
            self.discard_empty_tree(pid, &state);
            return false;
        }
        frozen.root_identity = Some(root_identity);
        // Both signal and cgroup paths cover the same tree. Each exact process
        // identity has one kernel freeze and potentially several owning roots.
        for target in tree.into_iter().rev() {
            if let Ok(Some(identity)) = self.identity(target)
                && (target != pid || identity == root_identity)
                && let Some(member) = self.acquire_member(identity)
            {
                frozen.members.push(member);
            }
        }
        if frozen.members.is_empty() {
            self.discard_empty_tree(pid, &state);
            false
        } else {
            true
        }
    }

    // Keep the root lock until the empty registry entry is removed; otherwise
    // another operation could repopulate it between unlock and removal.
    #[allow(clippy::significant_drop_tightening)]
    fn resume(&self, pid: u32) -> bool {
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        let state = self.root_state(pid);
        let mut frozen = lock(&state);
        // Thaw parents before children, using the original identities. Only the
        // final owner performs a kernel thaw, and failures remain retryable.
        frozen.members.reverse();
        frozen.members.retain(|member| !self.release_member(member));
        frozen.members.reverse();
        if frozen.members.is_empty() {
            frozen.root_identity = None;
            self.discard_empty_tree(pid, &state);
            true
        } else {
            false
        }
    }
}

fn parent_pid_from_stat(stat: &[u8]) -> Option<u32> {
    let close = stat.iter().rposition(|&byte| byte == b')')?;
    let tail = stat.get(close + 1..)?;
    let mut fields = tail.split(u8::is_ascii_whitespace).filter(|field| !field.is_empty());
    let _state = fields.next()?;
    let parent = fields.next()?;
    // Require a complete PPID field, including a following field.
    let _next = fields.next()?;
    std::str::from_utf8(parent).ok()?.parse().ok()
}

fn read_parent_pid(path: &Path) -> Option<u32> {
    let mut file = fs::File::open(path).ok()?;
    // The parent is near the beginning of stat. A single fixed-buffer read
    // avoids allocating a String and reading the rest of every proc entry.
    let mut prefix = [0_u8; 256];
    let count = file.read(&mut prefix).ok()?;
    if let Some(parent) = parent_pid_from_stat(&prefix[..count]) {
        return Some(parent);
    }
    let mut rest = prefix[..count].to_vec();
    file.read_to_end(&mut rest).ok()?;
    parent_pid_from_stat(&rest)
}

fn process_tree_from_parents(root_pid: u32, parents: &[(u32, u32)]) -> Vec<u32> {
    if !parents.iter().any(|&(pid, _)| pid == root_pid) {
        return Vec::new();
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, parent) in parents {
        children.entry(parent).or_default().push(pid);
    }
    let mut seen = std::collections::HashSet::from([root_pid]);
    let mut result = vec![root_pid];
    let mut frontier = vec![root_pid];
    while let Some(parent) = frontier.pop() {
        for &child in children.get(&parent).into_iter().flatten() {
            if seen.insert(child) {
                result.push(child);
                frontier.push(child);
            }
        }
    }
    result
}

fn is_safe_app_cgroup(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.contains("app-") || text.contains("snap.") || text.contains("/app.slice/")
}

fn is_smu_freeze_cgroup(path: &Path, pid: u32) -> bool {
    path.file_name()
        .is_some_and(|name| name == FREEZE_GROUP_NAME || name == freeze_group_name(pid).as_str())
}

const fn should_try_helper(raw_error: i32, helper_eligible: bool) -> bool {
    helper_eligible && (raw_error == libc::EACCES || raw_error == libc::EPERM)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Debug, Default)]
    struct FakeSignalSender {
        existing: Mutex<Vec<u32>>,
        events: Mutex<Vec<(u32, i32)>>,
        failures: Mutex<Vec<(u32, i32)>>,
    }

    impl FakeSignalSender {
        fn with_existing(pids: &[u32]) -> Self {
            Self { existing: Mutex::new(pids.to_vec()), ..Self::default() }
        }

        fn events(&self) -> Vec<(u32, i32)> {
            self.events.lock().expect("signal event lock").clone()
        }
    }

    impl SignalSender for FakeSignalSender {
        fn send(&self, pid: u32, signal: i32) -> Result<(), i32> {
            if !self.existing.lock().expect("existing pid lock").contains(&pid) {
                return Err(libc::ESRCH);
            }
            if signal != 0 {
                self.events.lock().expect("signal event lock").push((pid, signal));
            }
            if lock(&self.failures).contains(&(pid, signal)) {
                return Err(libc::EPERM);
            }
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct FakeHelper {
        available: bool,
        result: bool,
        events: Mutex<Vec<(u32, bool)>>,
    }

    impl FreezeHelperClient for FakeHelper {
        fn is_available(&self) -> bool {
            self.available
        }

        fn set_suspended(&self, pid: u32, suspended: bool) -> bool {
            self.events.lock().expect("helper event lock").push((pid, suspended));
            self.result
        }
    }

    #[derive(Debug)]
    struct FakeAuthorization(bool);

    impl FreezeHelperAuthorization for FakeAuthorization {
        fn wait_until_authorized(&self) -> bool {
            self.0
        }
    }

    fn temp_roots(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("smu-process-control-{name}-{nonce}"));
        let proc_root = root.join("proc");
        let cgroup_root = root.join("cgroup");
        fs::create_dir_all(&proc_root).expect("fake proc root should be created");
        fs::create_dir_all(&cgroup_root).expect("fake cgroup root should be created");
        (root, proc_root, cgroup_root)
    }

    fn write_proc(proc_root: &Path, pid: u32, parent: u32, tracer: u32, cgroup: &str) {
        let process = proc_root.join(pid.to_string());
        fs::create_dir_all(&process).expect("fake process should be created");
        fs::write(process.join("comm"), format!("p{pid}\n")).expect("comm should be written");
        fs::write(
            process.join("stat"),
            format!("{pid} (p{pid}) S {parent} {} 123\n", "0 ".repeat(17).trim_end()),
        )
        .expect("stat should be written");
        fs::write(process.join("status"), format!("TracerPid:\t{tracer}\n"))
            .expect("status should be written");
        fs::write(process.join("cgroup"), format!("0::/{cgroup}\n"))
            .expect("cgroup should be written");
    }

    fn control_with_signals(
        proc_root: &Path,
        cgroup_root: &Path,
        sender: Arc<FakeSignalSender>,
    ) -> ProcCgroupProcessControl {
        ProcCgroupProcessControl {
            proc_root: proc_root.to_path_buf(),
            cgroup_root: cgroup_root.to_path_buf(),
            signal_sender: sender,
            helper: Arc::new(FakeHelper::default()),
            authorization: Arc::new(FakeAuthorization(false)),
            frozen_trees: Mutex::default(),
            shared_members: Mutex::default(),
        }
    }

    #[test]
    fn stat_parent_parser_handles_spaces_parentheses_and_non_utf8_comm() {
        assert_eq!(parent_pid_from_stat(b"42 (some ) name \xff) S 123 456 0"), Some(123));
        assert_eq!(parent_pid_from_stat(b"42 (name) S 12"), None);
        assert_eq!(parent_pid_from_stat(b"42 (name) S 12 34"), Some(12));
        assert_eq!(parent_pid_from_stat(b"42 (name) S 0 34"), Some(0));
    }

    #[test]
    fn process_tree_matches_cpp_depth_first_frontier_shape() {
        let parents = [(10, 1), (11, 10), (12, 10), (13, 12)];
        assert_eq!(process_tree_from_parents(10, &parents), [10, 11, 12, 13]);
        assert!(process_tree_from_parents(99, &parents).is_empty());
    }

    #[test]
    fn rosemary_player_fast_path_suspends_only_the_verified_host() {
        use std::os::unix::fs::symlink;
        let (root, proc_root, cgroup_root) = temp_roots("rosemary-fast-path");
        write_proc(&proc_root, 20, 1, 0, "plain.scope");
        write_proc(&proc_root, 21, 20, 0, "plain.scope");
        let bundle = root.join("RobloxPlayer.app");
        for relative in ["Contents/MacOS/RobloxPlayer", "Contents/Resources/ssl/cacert.pem"] {
            let file = bundle.join(relative);
            fs::create_dir_all(file.parent().expect("parent")).expect("bundle directory");
            fs::write(file, "").expect("bundle file");
        }
        symlink("/custom/bin/rosemary", proc_root.join("20/exe")).expect("host executable");
        fs::write(
            proc_root.join("20/cmdline"),
            format!("/custom/bin/rosemary\0{}\0", bundle.display()),
        )
        .expect("launch target");
        let sender = Arc::new(FakeSignalSender::with_existing(&[20, 21]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(20));
        assert!(control.resume(20));
        assert_eq!(sender.events(), [(20, libc::SIGSTOP), (20, libc::SIGCONT)]);
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn signal_fallback_suspends_children_before_parent_and_resumes_parent_first() {
        let (root, proc_root, cgroup_root) = temp_roots("signals");
        write_proc(&proc_root, 10, 1, 0, "plain.scope");
        write_proc(&proc_root, 11, 10, 0, "plain.scope");
        write_proc(&proc_root, 12, 10, 0, "plain.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[10, 11, 12]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());

        assert!(control.suspend(10));
        assert_eq!(
            sender.events(),
            [(12, libc::SIGSTOP), (11, libc::SIGSTOP), (10, libc::SIGSTOP)]
        );
        sender.events.lock().expect("signal event lock").clear();
        assert!(control.resume(10));
        assert_eq!(
            sender.events(),
            [(10, libc::SIGCONT), (11, libc::SIGCONT), (12, libc::SIGCONT)]
        );
        fs::remove_dir_all(root).expect("fixture should be removable");
    }

    #[test]
    fn overlapping_roots_release_only_the_last_owner_in_either_order() {
        let (root, proc_root, cgroup_root) = temp_roots("shared-owners");
        write_proc(&proc_root, 10, 1, 0, "plain.scope");
        write_proc(&proc_root, 11, 10, 0, "plain.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[10, 11]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        for child_first in [false, true] {
            assert!(control.suspend(10));
            assert!(control.suspend(11));
            lock(&sender.events).clear();
            if child_first {
                assert!(control.resume(11));
                assert!(sender.events().is_empty());
                assert!(control.resume(10));
            } else {
                assert!(control.resume(10));
                assert_eq!(sender.events(), [(10, libc::SIGCONT)]);
                assert!(control.resume(11));
            }
            assert_eq!(sender.events(), [(10, libc::SIGCONT), (11, libc::SIGCONT)]);
        }
        assert!(control.resume_all_tracked().is_empty());
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn repeated_suspend_reasserts_signal_and_does_not_add_an_owner() {
        let (root, proc_root, cgroup_root) = temp_roots("external-resume");
        write_proc(&proc_root, 10, 1, 0, "plain.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[10]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(10));
        assert!(control.suspend(10));
        lock(&sender.failures).push((10, libc::SIGSTOP));
        assert!(!control.suspend(10));
        lock(&sender.failures).clear();
        assert!(control.resume(10));
        assert_eq!(
            sender.events(),
            [(10, libc::SIGSTOP), (10, libc::SIGSTOP), (10, libc::SIGSTOP), (10, libc::SIGCONT)]
        );
        assert!(control.resume_all_tracked().is_empty());
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn safe_app_cgroup_uses_child_freezer_before_signals() {
        let (root, proc_root, cgroup_root) = temp_roots("cgroup");
        fs::write(cgroup_root.join("cgroup.controllers"), "cpu memory")
            .expect("controller marker should be written");
        let current = cgroup_root.join("user.slice/app-test.scope");
        fs::create_dir_all(&current).expect("fake current cgroup should be created");
        write_proc(&proc_root, 20, 1, 0, "user.slice/app-test.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[20]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());

        assert!(control.suspend(20));
        let child = current.join(freeze_group_name(20));
        assert_eq!(
            fs::read_to_string(child.join("cgroup.procs")).expect("child procs should exist"),
            "20"
        );
        assert_eq!(
            fs::read_to_string(child.join("cgroup.freeze")).expect("freeze state should exist"),
            "1"
        );
        assert!(sender.events().is_empty());

        fs::write(proc_root.join("20/cgroup"), "0::/user.slice/app-test.scope/smu_freeze-20\n")
            .expect("fake moved cgroup should be updated");
        assert!(control.resume(20));
        assert_eq!(
            fs::read_to_string(child.join("cgroup.freeze")).expect("thaw state should exist"),
            "0"
        );
        assert_eq!(
            fs::read_to_string(current.join("cgroup.procs")).expect("parent procs should exist"),
            "20"
        );
        assert!(sender.events().is_empty());
        fs::remove_dir_all(root).expect("fixture should be removable");
    }

    #[test]
    fn resume_uses_original_tree_and_retries_failed_children_even_after_parent_exits() {
        let (root, proc_root, cgroup_root) = temp_roots("reparent");
        write_proc(&proc_root, 10, 1, 0, "plain.scope");
        write_proc(&proc_root, 11, 10, 0, "plain.scope");
        write_proc(&proc_root, 12, 10, 0, "plain.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[10, 11, 12]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(10));
        fs::remove_dir_all(proc_root.join("10")).expect("root process exits");
        write_proc(&proc_root, 11, 1, 0, "plain.scope");
        write_proc(&proc_root, 12, 1, 0, "plain.scope");
        lock(&sender.events).clear();
        lock(&sender.failures).push((11, libc::SIGCONT));
        assert!(!control.resume(10));
        assert_eq!(sender.events(), [(11, libc::SIGCONT), (12, libc::SIGCONT)]);
        lock(&sender.events).clear();
        lock(&sender.failures).clear();
        assert!(control.resume(10));
        assert_eq!(sender.events(), [(11, libc::SIGCONT)]);
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn shutdown_cleanup_releases_all_tracked_roots() {
        let (root, proc_root, cgroup_root) = temp_roots("shutdown");
        write_proc(&proc_root, 10, 1, 0, "plain.scope");
        write_proc(&proc_root, 20, 1, 0, "plain.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[10, 20]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(10));
        assert!(control.suspend(20));
        lock(&sender.events).clear();
        assert!(control.resume_all_tracked().is_empty());
        assert_eq!(sender.events(), [(10, libc::SIGCONT), (20, libc::SIGCONT)]);
        assert!(lock(&control.frozen_trees).is_empty());
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn reused_pid_is_not_resumed() {
        let (root, proc_root, cgroup_root) = temp_roots("reused");
        write_proc(&proc_root, 10, 1, 0, "plain.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[10]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(10));
        let stat = proc_root.join("10/stat");
        let previous = fs::read_to_string(&stat).expect("stat");
        fs::write(stat, previous.replace("123", "456")).expect("new generation");
        lock(&sender.events).clear();
        assert!(control.resume(10));
        assert!(sender.events().is_empty());
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn cgroup_targets_in_same_scope_are_independent_and_tree_children_are_included() {
        let (root, proc_root, cgroup_root) = temp_roots("isolated");
        fs::write(cgroup_root.join("cgroup.controllers"), "cpu").expect("marker");
        let current = cgroup_root.join("app-test.scope");
        fs::create_dir_all(&current).expect("scope");
        for (pid, parent) in [(20, 1), (21, 20), (30, 1)] {
            write_proc(&proc_root, pid, parent, 0, "app-test.scope");
        }
        let sender = Arc::new(FakeSignalSender::with_existing(&[20, 21, 30]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(20));
        assert!(control.suspend(30));
        for pid in [20, 21, 30] {
            let group = freeze_group_name(pid);
            assert_eq!(
                fs::read_to_string(current.join(&group).join("cgroup.freeze")).expect("freeze"),
                "1"
            );
            fs::write(
                proc_root.join(format!("{pid}/cgroup")),
                format!("0::/app-test.scope/{group}\n"),
            )
            .expect("migration");
        }
        assert!(control.resume(20));
        for pid in [20, 21] {
            assert_eq!(
                fs::read_to_string(current.join(freeze_group_name(pid)).join("cgroup.freeze"))
                    .expect("thaw"),
                "0"
            );
        }
        assert_eq!(
            fs::read_to_string(current.join(freeze_group_name(30)).join("cgroup.freeze"))
                .expect("untouched"),
            "1"
        );
        assert!(control.resume(30));
        assert!(sender.events().is_empty());
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn overlapping_cgroup_roots_reassert_and_thaw_only_on_last_release() {
        let (root, proc_root, cgroup_root) = temp_roots("shared-freezer");
        fs::write(cgroup_root.join("cgroup.controllers"), "cpu").expect("marker");
        let current = cgroup_root.join("app-test.scope");
        fs::create_dir_all(&current).expect("scope");
        for (pid, parent) in [(20, 1), (21, 20)] {
            write_proc(&proc_root, pid, parent, 0, "app-test.scope");
        }
        let sender = Arc::new(FakeSignalSender::with_existing(&[20, 21]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(20));
        for pid in [20, 21] {
            fs::write(
                proc_root.join(format!("{pid}/cgroup")),
                format!("0::/app-test.scope/{}\n", freeze_group_name(pid)),
            )
            .expect("migration");
        }
        assert!(control.suspend(21));
        let freeze = current.join(freeze_group_name(21)).join("cgroup.freeze");
        fs::write(&freeze, "0").expect("external thaw");
        assert!(control.suspend(21));
        assert_eq!(fs::read_to_string(&freeze).expect("freeze"), "1");
        assert!(control.resume(20));
        assert_eq!(fs::read_to_string(&freeze).expect("still owned"), "1");
        assert!(control.resume(21));
        assert_eq!(fs::read_to_string(&freeze).expect("thawed"), "0");
        assert!(sender.events().is_empty());
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn cgroup_thaw_failure_does_not_fall_back_to_sigcont() {
        let (root, proc_root, cgroup_root) = temp_roots("thaw-failure");
        fs::write(cgroup_root.join("cgroup.controllers"), "cpu").expect("marker");
        let current = cgroup_root.join("app-test.scope");
        fs::create_dir_all(&current).expect("scope");
        write_proc(&proc_root, 20, 1, 0, "app-test.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[20]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(control.suspend(20));
        fs::write(proc_root.join("20/cgroup"), "0::/app-test.scope/smu_freeze-20\n")
            .expect("migration");
        let freeze = current.join(freeze_group_name(20)).join("cgroup.freeze");
        fs::remove_file(&freeze).expect("remove control file");
        fs::create_dir(&freeze).expect("simulate write failure");
        assert!(!control.resume(20));
        assert!(sender.events().is_empty());
        fs::remove_dir(&freeze).expect("restore control file");
        fs::write(&freeze, "1").expect("restore freezer");
        assert!(control.resume(20));
        assert_eq!(fs::read_to_string(freeze).expect("thaw"), "0");
        fs::remove_dir_all(root).expect("fixture cleanup");
    }

    #[test]
    fn ptraced_process_refuses_sigstop_when_cgroup_v2_is_unavailable() {
        let (root, proc_root, cgroup_root) = temp_roots("ptraced");
        write_proc(&proc_root, 30, 1, 99, "plain.scope");
        let sender = Arc::new(FakeSignalSender::with_existing(&[30]));
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());

        assert!(!control.suspend(30));
        assert!(sender.events().is_empty());
        fs::remove_dir_all(root).expect("fixture should be removable");
    }

    #[test]
    fn helper_eligibility_matches_cpp_permission_rule() {
        assert!(should_try_helper(libc::EACCES, true));
        assert!(should_try_helper(libc::EPERM, true));
        assert!(!should_try_helper(libc::ENOENT, true));
        assert!(!should_try_helper(libc::EACCES, false));
    }

    #[test]
    fn cgroup_path_classification_matches_cpp_strings() {
        assert!(is_safe_app_cgroup(Path::new("/sys/fs/cgroup/user.slice/app-foo.scope")));
        assert!(is_safe_app_cgroup(Path::new("/sys/fs/cgroup/snap.foo.scope")));
        assert!(is_safe_app_cgroup(Path::new("/sys/fs/cgroup/app.slice/game")));
        assert!(!is_safe_app_cgroup(Path::new("/sys/fs/cgroup/user.slice/plain.scope")));
        assert!(is_smu_freeze_cgroup(
            Path::new("/sys/fs/cgroup/user.slice/app-foo.scope/smu_freeze"),
            20
        ));
    }

    #[test]
    fn unavailable_pid_short_circuits_without_signals() {
        let (root, proc_root, cgroup_root) = temp_roots("missing");
        let sender = Arc::new(FakeSignalSender::default());
        let control = control_with_signals(&proc_root, &cgroup_root, sender.clone());
        assert!(!control.suspend(1234));
        assert!(sender.events().is_empty());
        fs::remove_dir_all(root).expect("fixture should be removable");
    }
}
