//! Freeze process-control compatibility semantics.
//!
//! The traced oracle preserves C++ behavior; live cleanup retains unsuccessful resumes.

use crate::trace::{LaneId, TraceRecorder};

/// Runtime state owned by Freeze's process-control path.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TargetSuspendState {
    pub target_pids: Vec<u32>,
    pub frozen_pids: Vec<u32>,
    pub freeze_suspended: bool,
}

/// Observable result of one suspend/resume request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TargetSuspendOutcome {
    pub any_success: bool,
    pub warning: bool,
    pub reset_freeze_start: bool,
}

/// Executes one request with the exact current C++ refresh and partial-success semantics.
#[must_use]
pub fn execute_target_suspend_request<RefreshFn, SetPidSuspendedFn>(
    trace: &mut TraceRecorder,
    lane: LaneId,
    state: &mut TargetSuspendState,
    suspended: bool,
    refresh: RefreshFn,
    set_pid_suspended: SetPidSuspendedFn,
) -> TargetSuspendOutcome
where
    RefreshFn: FnMut() -> Vec<u32>,
    SetPidSuspendedFn: FnMut(u32, bool) -> bool,
{
    let mut observer = TraceSuspendObserver { trace, lane };
    execute_target_suspend_request_with_observer(
        state,
        suspended,
        refresh,
        set_pid_suspended,
        &mut observer,
    )
}

/// Live process-control state machine. Keep only successfully suspended targets, and retain
/// failed resumes for retry rather than reproducing the legacy C++ cleanup bug.
#[must_use]
pub fn execute_target_suspend_request_untraced<RefreshFn, SetPidSuspendedFn>(
    state: &mut TargetSuspendState,
    suspended: bool,
    refresh: RefreshFn,
    set_pid_suspended: SetPidSuspendedFn,
) -> TargetSuspendOutcome
where
    RefreshFn: FnMut() -> Vec<u32>,
    SetPidSuspendedFn: FnMut(u32, bool) -> bool,
{
    let mut refresh = refresh;
    let mut set_pid_suspended = set_pid_suspended;
    let mut outcome = TargetSuspendOutcome::default();
    if !suspended {
        // Do not lose a process merely because another process resumed successfully.
        state.frozen_pids.retain(|&pid| {
            let success = set_pid_suspended(pid, false);
            outcome.any_success |= success;
            !success
        });
        outcome.warning = !state.frozen_pids.is_empty();
        state.freeze_suspended = outcome.warning;
        return outcome;
    }

    if state.target_pids.is_empty() {
        state.target_pids = refresh();
    }
    let initial = state.target_pids.clone();
    let mut attempt = |pids: &[u32]| {
        let mut any_success = false;
        for &pid in pids {
            let success = set_pid_suspended(pid, true);
            any_success |= success;
            if success && !state.frozen_pids.contains(&pid) {
                state.frozen_pids.push(pid);
            }
        }
        any_success
    };
    outcome.any_success = attempt(&initial);
    if !outcome.any_success && !initial.is_empty() {
        state.target_pids = refresh();
        if state.target_pids != initial {
            outcome.any_success = attempt(&state.target_pids);
        }
    }
    state.freeze_suspended = !state.frozen_pids.is_empty();
    outcome.reset_freeze_start = outcome.any_success;
    outcome.warning = !outcome.any_success && !initial.is_empty();
    outcome
}

trait TargetSuspendObserver {
    fn refreshed(&mut self, pids: &[u32]);
    fn attempted(&mut self, pid: u32, suspended: bool, success: bool);
}

struct TraceSuspendObserver<'a> {
    trace: &'a mut TraceRecorder,
    lane: LaneId,
}

impl TargetSuspendObserver for TraceSuspendObserver<'_> {
    fn refreshed(&mut self, pids: &[u32]) {
        self.trace.process_target_refresh(self.lane, pids.to_vec());
    }

    fn attempted(&mut self, pid: u32, suspended: bool, success: bool) {
        self.trace.process_suspend_attempt(self.lane, pid, suspended, success);
    }
}

fn execute_target_suspend_request_with_observer<RefreshFn, SetPidSuspendedFn, Observer>(
    state: &mut TargetSuspendState,
    suspended: bool,
    mut refresh: RefreshFn,
    mut set_pid_suspended: SetPidSuspendedFn,
    observer: &mut Observer,
) -> TargetSuspendOutcome
where
    RefreshFn: FnMut() -> Vec<u32>,
    SetPidSuspendedFn: FnMut(u32, bool) -> bool,
    Observer: TargetSuspendObserver,
{
    if suspended {
        if state.target_pids.is_empty() {
            state.target_pids = refresh();
            observer.refreshed(&state.target_pids);
        }
        if state.target_pids.is_empty() {
            return TargetSuspendOutcome::default();
        }
        state.frozen_pids.clone_from(&state.target_pids);
    }

    let mut any_success = false;
    for &pid in &state.frozen_pids {
        let success = set_pid_suspended(pid, suspended);
        observer.attempted(pid, suspended, success);
        any_success = success || any_success;
    }

    if !any_success && suspended {
        let previous_pids = state.frozen_pids.clone();
        state.target_pids = refresh();
        observer.refreshed(&state.target_pids);
        if !state.target_pids.is_empty() && state.target_pids != previous_pids {
            state.frozen_pids.clone_from(&state.target_pids);
            for &pid in &state.frozen_pids {
                let success = set_pid_suspended(pid, true);
                observer.attempted(pid, true, success);
                any_success = success || any_success;
            }
        }
    }

    let mut outcome = TargetSuspendOutcome { any_success, ..TargetSuspendOutcome::default() };
    if any_success {
        state.freeze_suspended = suspended;
        outcome.reset_freeze_start = suspended;
        if !suspended {
            state.frozen_pids.clear();
        }
    } else if !state.frozen_pids.is_empty() {
        outcome.warning = true;
    }
    outcome
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::{TargetSuspendState, execute_target_suspend_request};
    use crate::trace::{LaneId, TraceAction, TraceRecorder};
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::collections::VecDeque;

    const RUNTIME_FIXTURE: &str = include_str!("../../../../compat/timing/runtime_cases.json");

    #[derive(Debug, Deserialize)]
    struct Fixture {
        target_suspend_cases: Vec<TargetSuspendCase>,
    }

    #[derive(Debug, Deserialize)]
    #[allow(clippy::struct_excessive_bools)]
    struct TargetSuspendCase {
        name: String,
        spec: TargetSuspendSpec,
        any_success: bool,
        warning: bool,
        reset_freeze_start: bool,
        target_pids: Vec<u32>,
        frozen_pids: Vec<u32>,
        freeze_suspended: bool,
        events: Vec<Value>,
    }

    #[derive(Debug, Deserialize)]
    struct TargetSuspendSpec {
        target_pids: Vec<u32>,
        frozen_pids: Vec<u32>,
        freeze_suspended: bool,
        request_suspended: bool,
        refresh_results: Vec<Vec<u32>>,
        attempt_results: Vec<bool>,
    }

    fn fixture() -> Fixture {
        serde_json::from_str(RUNTIME_FIXTURE)
            .expect("C++ generated runtime compatibility fixture should parse")
    }

    fn events_json(trace: &TraceRecorder) -> Vec<Value> {
        trace
            .events()
            .iter()
            .filter_map(|event| match &event.action {
                TraceAction::ProcessTargetRefresh { pids } => {
                    Some(json!({"action": "refresh_targets", "pids": pids}))
                }
                TraceAction::ProcessSuspendAttempt { pid, suspended, success } => Some(json!({
                    "action": "set_pid_suspended",
                    "pid": pid,
                    "suspended": suspended,
                    "success": success,
                })),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn live_partial_resume_keeps_only_unreleased_targets() {
        use super::execute_target_suspend_request_untraced as execute;
        let mut state =
            TargetSuspendState { target_pids: vec![10, 20, 30], ..TargetSuspendState::default() };
        let _ = execute(&mut state, true, Vec::new, |pid, _| pid != 30);
        assert_eq!(state.frozen_pids, [10, 20]);
        let outcome = execute(&mut state, false, Vec::new, |pid, _| pid == 20);
        assert!(outcome.any_success && outcome.warning);
        assert_eq!(state.frozen_pids, [10]);
        assert!(state.freeze_suspended);
        let outcome = execute(&mut state, false, Vec::new, |pid, _| pid == 10);
        assert!(outcome.any_success && !outcome.warning);
        assert!(state.frozen_pids.is_empty());
        assert!(!state.freeze_suspended);
    }

    #[test]
    fn live_resuspend_does_not_forget_previous_unreleased_targets() {
        use super::execute_target_suspend_request_untraced as execute;
        let mut state = TargetSuspendState {
            target_pids: vec![20],
            frozen_pids: vec![10],
            freeze_suspended: true,
        };
        let _ = execute(&mut state, true, Vec::new, |_, _| true);
        assert_eq!(state.frozen_pids, [10, 20]);
    }

    #[test]
    fn cpp_target_suspend_process_control_cases_match() {
        for case in fixture().target_suspend_cases {
            let mut trace = TraceRecorder::default();
            let mut state = TargetSuspendState {
                target_pids: case.spec.target_pids,
                frozen_pids: case.spec.frozen_pids,
                freeze_suspended: case.spec.freeze_suspended,
            };
            let mut refresh_results: VecDeque<Vec<u32>> = case.spec.refresh_results.into();
            let mut attempt_results: VecDeque<bool> = case.spec.attempt_results.into();

            let outcome = execute_target_suspend_request(
                &mut trace,
                LaneId::CONTROLLER,
                &mut state,
                case.spec.request_suspended,
                || refresh_results.pop_front().unwrap_or_default(),
                |_pid, _suspended| attempt_results.pop_front().unwrap_or(false),
            );

            assert_eq!(outcome.any_success, case.any_success, "case {} success", case.name);
            assert_eq!(outcome.warning, case.warning, "case {} warning", case.name);
            assert_eq!(
                outcome.reset_freeze_start, case.reset_freeze_start,
                "case {} timer reset",
                case.name
            );
            assert_eq!(state.target_pids, case.target_pids, "case {} targets", case.name);
            assert_eq!(state.frozen_pids, case.frozen_pids, "case {} frozen", case.name);
            assert_eq!(
                state.freeze_suspended, case.freeze_suspended,
                "case {} suspended state",
                case.name
            );
            assert_eq!(events_json(&trace), case.events, "case {} events", case.name);
        }
    }
}
