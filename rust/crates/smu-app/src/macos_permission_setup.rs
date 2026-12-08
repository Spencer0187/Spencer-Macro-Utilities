use std::path::{Path, PathBuf};

pub const TITLE: &str = "macOS Input Permissions";
#[cfg(test)]
const SMU_BUNDLE_IDENTIFIER: &str = "com.spencer0187.smu";
const PERMISSION_REPAIR_MARKER: &str = "macos-permissions-may-need-repair";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MacosPermissionSetupStatus {
    pub accessibility_granted: bool,
    pub summary: String,
    pub details: String,
    pub action_message: String,
}

impl MacosPermissionSetupStatus {
    #[must_use]
    pub const fn permissions_required(&self) -> bool {
        !self.accessibility_granted
    }
}

fn status_from_permissions(
    accessibility_granted: bool,
    permission_repair_recommended: bool,
    action_message: String,
) -> MacosPermissionSetupStatus {
    let summary = if accessibility_granted {
        "Accessibility is granted.".to_owned()
    } else {
        "Enable Accessibility for global macro input. SMU will continue automatically.".to_owned()
    };
    let mut details = if accessibility_granted {
        String::new()
    } else {
        "Choose Open System Settings in the macOS permission dialog, then turn on SMU. If an existing enabled entry does not work, reset the Accessibility entry and approve SMU again.".to_owned()
    };
    if permission_repair_recommended {
        details.push_str(
            "\n\nSMU was just updated. If permissions do not work after this launch, reset the macOS permission entries and approve SMU again.",
        );
    }
    MacosPermissionSetupStatus { accessibility_granted, summary, details, action_message }
}

/// One native authorization prompt per launch, unless the user explicitly resets the entry.
#[derive(Debug, Default)]
struct AccessibilityPromptGate {
    issued: bool,
}

impl AccessibilityPromptGate {
    const fn begin(&mut self, trusted: bool) -> bool {
        if trusted || self.issued {
            return false;
        }
        self.issued = true;
        true
    }

    const fn reset(&mut self) {
        self.issued = false;
    }
}

fn permission_repair_marker_path(home: &Path) -> PathBuf {
    home.join("Library/Application Support/Spencer Macro Utilities").join(PERMISSION_REPAIR_MARKER)
}

fn app_bundle_from_executable(executable: &Path) -> Option<PathBuf> {
    let contents = executable.parent()?.parent()?;
    let bundle = contents.parent()?;
    (bundle.extension().and_then(|value| value.to_str()) == Some("app"))
        .then(|| bundle.to_path_buf())
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{
        AccessibilityPromptGate, MacosPermissionSetupStatus, Path, PathBuf,
        app_bundle_from_executable, permission_repair_marker_path, status_from_permissions,
    };
    use smu_display::macos::{accessibility_trusted, request_accessibility_permission};
    use std::fs;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        match mutex.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn consume_permission_repair_marker() -> bool {
        let Some(home) = std::env::var_os("HOME") else {
            return false;
        };
        let marker = permission_repair_marker_path(Path::new(&home));
        if !marker.exists() {
            return false;
        }
        // Match C++: once the marker was observed, show the repair advisory for this launch even if
        // removing the marker subsequently fails because Application Support became unwritable.
        let _ = fs::remove_file(marker);
        true
    }

    fn open_url(url: &str) -> bool {
        Command::new("/usr/bin/open").arg(url).status().is_ok_and(|status| status.success())
    }

    fn open_settings_pane(pane: &str) -> bool {
        let pane_url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
        open_url(&pane_url)
            || open_url("x-apple.systempreferences:com.apple.preference.security?Privacy")
    }

    fn open_accessibility_settings() -> bool {
        open_settings_pane("Privacy_Accessibility")
    }

    fn reset_tcc_service(service: &str) -> Result<(), String> {
        let bundle = current_app_bundle_path()?;
        let output = Command::new("/usr/libexec/PlistBuddy")
            .arg("-c")
            .arg("Print CFBundleIdentifier")
            .arg(bundle.join("Contents/Info.plist"))
            .output()
            .map_err(|error| format!("Could not read the current bundle identity: {error}"))?;
        let identifier = String::from_utf8_lossy(&output.stdout);
        let identifier = identifier.trim();
        if !output.status.success() || identifier.is_empty() {
            return Err("Could not resolve the current bundle identity.".to_owned());
        }
        let status = Command::new("/usr/bin/tccutil")
            .args(["reset", service, identifier])
            .status()
            .map_err(|error| format!("Failed to launch tccutil for {service}: {error}"))?;
        if status.success() {
            return Ok(());
        }
        if let Some(code) = status.code() {
            return Err(format!("tccutil reset {service} exited with code {code}."));
        }
        if let Some(signal) = status.signal() {
            return Err(format!("tccutil reset {service} was terminated by signal {signal}."));
        }
        Err(format!("tccutil reset {service} did not complete successfully."))
    }

    fn current_app_bundle_path() -> Result<PathBuf, String> {
        let executable = std::env::current_exe()
            .map_err(|error| format!("Could not resolve current macOS executable: {error}"))?;
        let executable = fs::canonicalize(executable)
            .map_err(|error| format!("Could not canonicalize current macOS executable: {error}"))?;
        app_bundle_from_executable(&executable).ok_or_else(|| {
            "Could not resolve current macOS app bundle path for restart.".to_owned()
        })
    }

    #[derive(Debug)]
    pub struct MacosPermissionSetupService {
        status: Mutex<MacosPermissionSetupStatus>,
        next_check: Mutex<Instant>,
        prompt_gate: Mutex<AccessibilityPromptGate>,
        permission_repair_recommended: bool,
    }

    impl MacosPermissionSetupService {
        #[must_use]
        pub fn new() -> Self {
            let permission_repair_recommended = consume_permission_repair_marker();
            let status = status_from_permissions(
                accessibility_trusted(),
                permission_repair_recommended,
                String::new(),
            );
            Self {
                status: Mutex::new(status),
                next_check: Mutex::new(Instant::now()),
                prompt_gate: Mutex::new(AccessibilityPromptGate::default()),
                permission_repair_recommended,
            }
        }

        fn refresh_with_message(&self, action_message: String) {
            *lock(&self.status) = status_from_permissions(
                accessibility_trusted(),
                self.permission_repair_recommended,
                action_message,
            );
        }

        /// Refresh Accessibility without prompting, at most twice per second.
        #[must_use]
        pub fn prepare(&self) -> MacosPermissionSetupStatus {
            let due = {
                let mut next_check = lock(&self.next_check);
                let now = Instant::now();
                if now >= *next_check {
                    *next_check = now + Duration::from_millis(500);
                    true
                } else {
                    false
                }
            };
            if due {
                let mut status = lock(&self.status);
                let trusted = accessibility_trusted();
                if status.accessibility_granted != trusted {
                    *status = status_from_permissions(
                        trusted,
                        self.permission_repair_recommended,
                        String::new(),
                    );
                }
            }
            lock(&self.status).clone()
        }

        /// Start the native consent flow exactly once; macOS adds SMU to the list.
        /// Do not open System Settings in parallel with the asynchronous native prompt.
        pub fn begin_accessibility_setup(&self) {
            let should_prompt = lock(&self.prompt_gate).begin(accessibility_trusted());
            if should_prompt {
                let _ = request_accessibility_permission();
                self.refresh_with_message(
                    "Choose Open System Settings in the macOS dialog and enable SMU.".to_owned(),
                );
            }
        }

        pub fn request_accessibility(&self) {
            if accessibility_trusted() {
                self.refresh_with_message("Accessibility is granted.".to_owned());
                return;
            }
            // Only an explicit subsequent click may reopen Settings. It never
            // queues another native permission prompt.
            let should_prompt = lock(&self.prompt_gate).begin(false);
            if should_prompt {
                let _ = request_accessibility_permission();
                self.refresh_with_message(
                    "Choose Open System Settings in the macOS dialog and enable SMU.".to_owned(),
                );
                return;
            }
            let message = if open_accessibility_settings() {
                "Enable SMU in Accessibility. This window will close automatically.".to_owned()
            } else {
                "Open System Settings > Privacy & Security > Accessibility to approve SMU."
                    .to_owned()
            };
            self.refresh_with_message(message);
        }

        pub fn reset_permission_entries(&self) {
            let message = match reset_tcc_service("Accessibility") {
                Ok(()) => {
                    lock(&self.prompt_gate).reset();
                    self.begin_accessibility_setup();
                    "Accessibility entry reset. Approve SMU through the macOS dialog.".to_owned()
                }
                Err(error) => format!("Could not reset the Accessibility entry: {error}"),
            };
            self.refresh_with_message(message);
        }
    }

    impl Default for MacosPermissionSetupService {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(target_os = "macos")]
pub use platform::MacosPermissionSetupService;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_cpp_permission_contract() {
        assert_eq!(TITLE, "macOS Input Permissions");
        assert_eq!(SMU_BUNDLE_IDENTIFIER, "com.spencer0187.smu");
    }

    #[test]
    fn status_explains_accessibility_only_and_repair_details() {
        let status = status_from_permissions(false, true, "action".to_owned());
        assert!(status.permissions_required());
        assert!(!status.accessibility_granted);
        assert!(status.summary.contains("continue automatically"));
        assert!(!status.details.contains("Screen Recording"));
        assert!(status.details.contains("SMU was just updated."));
        assert_eq!(status.action_message, "action");
    }

    #[test]
    fn native_prompt_is_once_per_launch_unless_explicitly_reset() {
        let mut gate = AccessibilityPromptGate::default();
        assert!(!gate.begin(true));
        assert!(gate.begin(false));
        for _ in 0..20 {
            assert!(!gate.begin(false));
            assert!(!gate.begin(true));
        }
        gate.reset();
        assert!(gate.begin(false));
        assert!(!gate.begin(false));
    }

    #[test]
    fn accessibility_alone_is_sufficient_for_startup() {
        let status = status_from_permissions(true, false, String::new());
        assert!(!status.permissions_required());
        assert!(!status.summary.contains("Screen Recording"));
    }

    #[test]
    fn bundle_path_requires_contents_macos_shape() {
        let executable = Path::new(
            "/Applications/Spencer Macro Utilities.app/Contents/MacOS/Spencer-Macro-Utilities",
        );
        assert_eq!(
            app_bundle_from_executable(executable),
            Some(PathBuf::from("/Applications/Spencer Macro Utilities.app"))
        );
        assert_eq!(app_bundle_from_executable(Path::new("/tmp/smu")), None);
    }

    #[test]
    fn repair_marker_path_matches_macos_updater_helper_contract() {
        assert_eq!(
            permission_repair_marker_path(Path::new("/Users/test")),
            PathBuf::from(
                "/Users/test/Library/Application Support/Spencer Macro Utilities/macos-permissions-may-need-repair"
            )
        );
    }
}
