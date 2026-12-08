//! Process discovery and selection services for the Rust rewrite.
//!
//! This crate starts with the compatibility-sensitive discovery half of the old `ProcessBackend`.
//! Process suspension and foreground-window integration remain separate capabilities so they can be
//! implemented without recreating the C++ platform-backend grab bag.

use std::collections::BTreeSet;
use std::io;

/// One process row used by selector compatibility logic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessRecord {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub command_name: Option<String>,
    pub executable_name: Option<String>,
    /// Whether this Linux host process is executing the Roblox Player guest under Rosemary.
    pub rosemary_player: bool,
}

impl ProcessRecord {
    #[must_use]
    pub const fn new(pid: u32) -> Self {
        Self {
            pid,
            parent_pid: None,
            command_name: None,
            executable_name: None,
            rosemary_player: false,
        }
    }
}

/// Source of process snapshots.
/// Process suspension/resume capability, kept separate from discovery so tests and platform
/// implementations can vary independently.
pub trait ProcessControl: Send + Sync {
    fn suspend(&self, pid: u32) -> bool;
    /// Return true if the target was released or is confirmed no longer running.
    fn resume(&self, pid: u32) -> bool;
}

/// Foreground-process eligibility capability kept independent from discovery and process control.
pub trait ProcessForeground: Send + Sync {
    fn is_foreground_process(&self, pid: u32) -> bool;
}

pub trait ProcessDiscovery: Send + Sync {
    /// Capture the currently visible process table.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the platform process table itself cannot be enumerated.
    fn snapshot(&self) -> io::Result<Vec<ProcessRecord>>;

    /// Find the first process matching the legacy SMU selector.
    ///
    /// # Errors
    ///
    /// Propagates process-table enumeration failures.
    fn find_process(&self, selector: &str) -> io::Result<Option<u32>> {
        self.find_all_processes(selector).map(|pids| pids.into_iter().next())
    }

    /// Find all processes matching the legacy SMU selector.
    ///
    /// # Errors
    ///
    /// Propagates process-table enumeration failures.
    fn find_all_processes(&self, selector: &str) -> io::Result<Vec<u32>> {
        self.snapshot().map(|records| select_all_processes(selector, &records))
    }

    /// Find the process SMU should treat as the main process.
    ///
    /// # Errors
    ///
    /// Propagates process-table enumeration failures.
    fn find_main_process(&self, selector: &str) -> io::Result<Option<u32>> {
        self.snapshot().map(|records| select_main_process(selector, &records))
    }
}

fn parse_pid_token(token: &str) -> Option<u32> {
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let parsed = token.parse::<u32>().ok()?;
    (parsed != 0).then_some(parsed)
}

const fn is_sober_alias(value: &str) -> bool {
    value.eq_ignore_ascii_case("sober")
}

const fn is_main_alias(value: &str) -> bool {
    value.eq_ignore_ascii_case("main")
}

fn process_matches_executable(record: &ProcessRecord, executable: &str) -> bool {
    // Rosemary is a shared runtime, not the guest executable. Never target its server or Studio.
    if executable.eq_ignore_ascii_case("rosemary") {
        return record.rosemary_player;
    }
    if record.command_name.as_deref() == Some(executable)
        || record.executable_name.as_deref() == Some(executable)
    {
        return true;
    }

    if is_sober_alias(executable) {
        let command_is_sober =
            record.command_name.as_deref().is_some_and(|value| value.eq_ignore_ascii_case("sober"));
        let executable_is_sober = record
            .executable_name
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("sober"));
        if command_is_sober || executable_is_sober {
            return true;
        }

        let command_is_main =
            record.command_name.as_deref().is_some_and(|value| value.eq_ignore_ascii_case("main"));
        if command_is_main && executable_is_sober {
            return true;
        }
    }

    if is_main_alias(executable) {
        let command_is_main =
            record.command_name.as_deref().is_some_and(|value| value.eq_ignore_ascii_case("main"));
        let executable_is_sober_or_unknown = record
            .executable_name
            .as_deref()
            .is_none_or(|value| value.eq_ignore_ascii_case("sober"));
        if command_is_main && executable_is_sober_or_unknown {
            return true;
        }
    }

    false
}

/// Apply the Linux selector rules, including the intentional Rosemary Player-only extension.
#[must_use]
pub fn select_all_processes(selector: &str, records: &[ProcessRecord]) -> Vec<u32> {
    let existing_pids: BTreeSet<u32> = records.iter().map(|record| record.pid).collect();
    let mut pids = Vec::new();
    let mut executable_tokens = Vec::new();

    for token in selector.split_ascii_whitespace() {
        if let Some(pid) = parse_pid_token(token) {
            if existing_pids.contains(&pid) {
                pids.push(pid);
            }
        } else {
            executable_tokens.push(token);
        }
    }

    if !executable_tokens.is_empty() {
        for record in records {
            if executable_tokens
                .iter()
                .any(|executable| process_matches_executable(record, executable))
            {
                pids.push(record.pid);
            }
        }
    }

    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Apply the current C++ main-process selection heuristic to a captured process table.
#[must_use]
pub fn select_main_process(selector: &str, records: &[ProcessRecord]) -> Option<u32> {
    let pids = select_all_processes(selector, records);
    if pids.is_empty() {
        return None;
    }

    if is_sober_alias(selector) || is_main_alias(selector) {
        for pid in &pids {
            let Some(record) = records.iter().find(|record| record.pid == *pid) else {
                continue;
            };
            let command_is_main = record
                .command_name
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("main"));
            let executable_is_sober = record
                .executable_name
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("sober"));
            if command_is_main && executable_is_sober {
                return Some(*pid);
            }
        }
    }

    if pids.len() == 1 {
        return pids.first().copied();
    }

    let pid_set: BTreeSet<u32> = pids.iter().copied().collect();
    for pid in &pids {
        let parent =
            records.iter().find(|record| record.pid == *pid).and_then(|record| record.parent_pid);
        if parent.is_none_or(|parent_pid| !pid_set.contains(&parent_pid)) {
            return Some(*pid);
        }
    }

    pids.first().copied()
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_normalize_process_name(value: &str) -> String {
    let basename = value.rsplit(['/', '\\']).next().unwrap_or(value);
    let mut normalized = basename.to_ascii_lowercase();
    if let Some(without_suffix) = normalized.strip_suffix(".exe") {
        normalized = without_suffix.to_owned();
    }
    if let Some(without_suffix) = normalized.strip_suffix(".app") {
        normalized = without_suffix.to_owned();
    }
    normalized
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_process_candidate_matches(candidate: &str, query: &str) -> bool {
    let normalized_query = macos_normalize_process_name(query);
    if normalized_query.is_empty() {
        return false;
    }
    let normalized_candidate = macos_normalize_process_name(candidate);
    if macos_is_roblox_player_alias(&normalized_query) {
        return matches!(
            normalized_candidate.as_str(),
            "roblox"
                | "robloxplayer"
                | "robloxplayerbeta"
                | "com.roblox.roblox"
                | "com.roblox.robloxplayer"
        );
    }
    normalized_candidate == normalized_query
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_is_roblox_player_alias(normalized_query: &str) -> bool {
    matches!(normalized_query, "roblox" | "robloxplayer" | "robloxplayerbeta")
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_select_main_pid(pids: &[u32], frontmost_pid: Option<u32>) -> Option<u32> {
    frontmost_pid.filter(|pid| pids.contains(pid)).or_else(|| pids.first().copied())
}

#[cfg(any(target_os = "windows", test))]
pub(crate) const fn windows_process_name_matches(candidate: &str, target: &str) -> bool {
    !target.is_empty() && candidate.eq_ignore_ascii_case(target)
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn newest_windows_process(entries: &[(u32, u64)]) -> Option<u32> {
    let mut selected = None;
    let mut newest_creation_time = 0_u64;
    for &(pid, creation_time) in entries {
        if selected.is_none() || creation_time > newest_creation_time {
            selected = Some(pid);
            newest_creation_time = creation_time;
        }
    }
    selected
}

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(test)]
mod tests {
    use super::{
        ProcessRecord, macos_normalize_process_name, macos_process_candidate_matches,
        macos_select_main_pid, newest_windows_process, select_all_processes, select_main_process,
        windows_process_name_matches,
    };

    fn record(
        pid: u32,
        parent_pid: Option<u32>,
        command_name: Option<&str>,
        executable_name: Option<&str>,
    ) -> ProcessRecord {
        ProcessRecord {
            pid,
            parent_pid,
            command_name: command_name.map(str::to_owned),
            rosemary_player: false,
            executable_name: executable_name.map(str::to_owned),
        }
    }

    #[test]
    fn numeric_and_named_selectors_sort_and_deduplicate_like_cpp() {
        let records = [
            record(42, Some(1), Some("RobloxPlayerBeta.exe"), None),
            record(7, Some(1), Some("other"), None),
            record(99, Some(1), None, Some("RobloxPlayerBeta.exe")),
        ];

        assert_eq!(
            select_all_processes("99 RobloxPlayerBeta.exe 42 99 0 +7", &records),
            vec![42, 99]
        );
    }

    #[test]
    fn sober_and_main_aliases_preserve_cpp_matching_rules() {
        let records = [
            record(10, Some(1), Some("sober"), Some("sober")),
            record(11, Some(10), Some("Main"), Some("sober")),
            record(12, Some(1), Some("MAIN"), None),
            record(13, Some(1), Some("Main"), Some("unrelated")),
        ];

        assert_eq!(select_all_processes("SoBeR", &records), vec![10, 11]);
        assert_eq!(select_all_processes("main", &records), vec![11, 12]);
    }

    #[test]
    fn exact_name_matching_remains_case_sensitive_outside_aliases() {
        let records = [
            record(2, Some(1), Some("RobloxPlayerBeta.exe"), None),
            record(3, Some(1), Some("robloxplayerbeta.exe"), None),
        ];

        assert_eq!(select_all_processes("RobloxPlayerBeta.exe", &records), vec![2]);
    }

    #[test]
    fn sober_main_process_is_preferred_over_launcher_tree_root() {
        let records = [
            record(20, Some(1), Some("sober"), Some("sober")),
            record(21, Some(20), Some("Main"), Some("sober")),
            record(22, Some(20), Some("sober"), Some("sober")),
        ];

        assert_eq!(select_main_process("sober", &records), Some(21));
        assert_eq!(select_main_process("MAIN", &records), Some(21));
    }

    #[test]
    fn generic_main_process_uses_first_sorted_tree_root() {
        let records = [
            record(40, Some(30), Some("game"), None),
            record(30, Some(1), Some("game"), None),
            record(50, Some(2), Some("game"), None),
        ];

        assert_eq!(select_main_process("game", &records), Some(30));
    }

    #[test]
    fn cyclic_parent_data_falls_back_to_lowest_pid() {
        let records =
            [record(8, Some(9), Some("game"), None), record(9, Some(8), Some("game"), None)];

        assert_eq!(select_main_process("game", &records), Some(8));
    }

    #[test]
    fn multi_token_selector_does_not_trigger_sober_special_main_override() {
        let records = [
            record(20, Some(1), Some("sober"), Some("sober")),
            record(21, Some(20), Some("Main"), Some("sober")),
        ];

        assert_eq!(select_main_process("sober 20", &records), Some(20));
    }

    #[test]
    fn macos_process_names_normalize_like_the_cpp_backend() {
        assert_eq!(macos_normalize_process_name("/Applications/Roblox.app"), "roblox");
        assert_eq!(
            macos_normalize_process_name("C:\\Games\\RobloxPlayerBeta.EXE"),
            "robloxplayerbeta"
        );
        assert_eq!(macos_normalize_process_name("RobloxStudio.app"), "robloxstudio");
    }

    #[test]
    fn macos_roblox_aliases_match_player_candidates_but_exclude_helpers() {
        for query in ["roblox", "RobloxPlayer", "ROBLOXPLAYERBETA.EXE"] {
            assert!(macos_process_candidate_matches("RobloxPlayerBeta.app", query));
            assert!(macos_process_candidate_matches("com.roblox.roblox", query));
            assert!(macos_process_candidate_matches("com.roblox.RobloxPlayer", query));
            for helper in [
                "RobloxStudio.app",
                "RobloxMenuBar.app",
                "com.roblox.RobloxPlayer.MenuBar",
                "RobloxPlayerInstaller",
                "RobloxCrashHandler",
                "com.roblox.RobloxStudio",
            ] {
                assert!(!macos_process_candidate_matches(helper, query), "{helper}");
            }
        }
        assert!(macos_process_candidate_matches("Discord.app", "discord"));
        assert!(!macos_process_candidate_matches("Discord Helper.app", "discord"));
    }

    #[test]
    fn macos_main_process_prefers_matching_frontmost_pid_then_first_sorted_pid() {
        let pids = [12, 44, 90];
        assert_eq!(macos_select_main_pid(&pids, Some(44)), Some(44));
        assert_eq!(macos_select_main_pid(&pids, Some(7)), Some(12));
        assert_eq!(macos_select_main_pid(&pids, None), Some(12));
        assert_eq!(macos_select_main_pid(&[], Some(44)), None);
    }

    #[test]
    fn windows_name_matching_is_case_insensitive_and_does_not_parse_selector_tokens() {
        assert!(windows_process_name_matches("RobloxPlayerBeta.exe", "robloxplayerbeta.EXE"));
        assert!(!windows_process_name_matches("RobloxPlayerBeta.exe", ""));
        assert!(!windows_process_name_matches("RobloxPlayerBeta.exe", "RobloxPlayerBeta.exe 123"));
    }

    #[test]
    fn windows_main_process_prefers_newest_creation_time_and_keeps_first_tie() {
        assert_eq!(newest_windows_process(&[]), None);
        assert_eq!(newest_windows_process(&[(10, 100), (11, 300), (12, 200)]), Some(11));
        assert_eq!(newest_windows_process(&[(20, 500), (21, 500)]), Some(20));
    }
}
