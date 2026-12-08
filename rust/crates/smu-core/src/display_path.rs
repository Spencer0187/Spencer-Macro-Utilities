//! Display-only filesystem path formatting.

use std::path::Path;
#[cfg(not(target_os = "windows"))]
use std::path::PathBuf;

// Rust's Windows canonicalize() uses extended-length paths. Normalize only
// their display representation, never the stored path or filesystem access.
#[cfg(any(target_os = "windows", test))]
fn windows_display_path(raw: &str, username: Option<&str>) -> String {
    let display = raw.strip_prefix(r"\\?\UNC\").map_or_else(
        || {
            // Keep special device and volume GUID paths unambiguous.
            raw.strip_prefix(r"\\?\")
                .filter(|drive| {
                    drive.as_bytes().get(0..3).is_some_and(|prefix| {
                        prefix[0].is_ascii_alphabetic() && prefix[1..] == *b":\x5c"
                    })
                })
                .unwrap_or(raw)
                .to_owned()
        },
        |unc| format!(r"\\{unc}"),
    );
    if let Some(username) = username.filter(|value| !value.is_empty()) {
        let prefix = format!(r"C:\Users\{username}");
        if let Some(head) = display.get(..prefix.len())
            && head.eq_ignore_ascii_case(&prefix)
        {
            let suffix = &display[prefix.len()..];
            if suffix.is_empty() || suffix.starts_with('\\') || suffix.starts_with('/') {
                return format!(r"C:\Users\%USERNAME%{suffix}");
            }
        }
    }
    display
}

// Only remove prefixes for ordinary DOS and UNC paths; volume GUID and
// device paths have no equivalent conventional spelling.
#[cfg(any(target_os = "windows", test))]
fn normalize_windows_diagnostic(message: &str) -> String {
    const PREFIX: &str = r"\\?\";
    let mut rest = message;
    let mut result = String::with_capacity(message.len());
    while let Some(index) = rest.find(PREFIX) {
        result.push_str(&rest[..index]);
        rest = &rest[index + PREFIX.len()..];
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            result.push_str(r"\\");
            rest = unc;
        } else if !rest
            .as_bytes()
            .get(..3)
            .is_some_and(|prefix| prefix[0].is_ascii_alphabetic() && prefix[1..] == *b":\x5c")
        {
            result.push_str(PREFIX);
        }
    }
    result.push_str(rest);
    result
}

/// Format an already-composed diagnostic for display. Leave non-Windows text
/// and special Windows device paths unchanged; do not use for stored data.
#[must_use]
#[cfg_attr(not(target_os = "windows"), allow(clippy::missing_const_for_fn))]
pub fn display_diagnostic(message: &str) -> std::borrow::Cow<'_, str> {
    #[cfg(target_os = "windows")]
    {
        if message.contains(r"\\?\") {
            return std::borrow::Cow::Owned(normalize_windows_diagnostic(message));
        }
    }
    std::borrow::Cow::Borrowed(message)
}

/// Human-readable path for UI and diagnostics, with the home directory redacted.
/// Never use this representation for filesystem access.
#[must_use]
pub fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(target_os = "windows")]
    {
        windows_display_path(&raw, std::env::var("USERNAME").ok().as_deref())
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
            let home = PathBuf::from(home).to_string_lossy().into_owned();
            if let Some(suffix) = raw.strip_prefix(&home) {
                return format!("$HOME{suffix}");
            }
        }
        raw.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_prefixes_normalize_multiple_paths_without_corrupting_special_paths() {
        let message = r"Failed at \\?\D:\Downloads\one.smus and \\?\UNC\server\share\two.smus; device \\?\Volume{fixture}\keep; \\.\pipe\keep";
        assert_eq!(
            normalize_windows_diagnostic(message),
            r"Failed at D:\Downloads\one.smus and \\server\share\two.smus; device \\?\Volume{fixture}\keep; \\.\pipe\keep"
        );
        assert_eq!(normalize_windows_diagnostic("ordinary warning"), "ordinary warning");
    }

    #[test]
    fn windows_paths_remove_only_display_prefix_and_hide_username() {
        let cases = [
            (
                r"\\?\D:\Downloads\inverse laugh glide.smus",
                r"D:\Downloads\inverse laugh glide.smus",
            ),
            (r"\\?\UNC\server\share\macro.smus", r"\\server\share\macro.smus"),
            (
                r"\\?\C:\Users\Example\Downloads\macro.smus",
                r"C:\Users\%USERNAME%\Downloads\macro.smus",
            ),
            (r"C:\Users\ExampleOther\macro.smus", r"C:\Users\ExampleOther\macro.smus"),
            (r"\\?\Volume{fixture}\macro.smus", r"\\?\Volume{fixture}\macro.smus"),
            (r"\\.\device", r"\\.\device"),
        ];
        for (raw, expected) in cases {
            assert_eq!(windows_display_path(raw, Some("example")), expected);
        }
    }
}
