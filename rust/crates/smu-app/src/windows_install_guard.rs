use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Storage::FileSystem::FILE_SHARE_READ,
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
};

fn local_app_data() -> std::io::Result<PathBuf> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: SHGetKnownFolderPath returns a COM-allocated NUL-terminated buffer.
    unsafe {
        let status =
            SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, std::ptr::null_mut(), &raw mut raw);
        if status < 0 || raw.is_null() {
            return Err(std::io::Error::other(
                "Could not resolve the Windows local application directory.",
            ));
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

/// Prevent manual replacement while an installed SMU process is running.
/// Portable and developer builds are not affected.
pub fn acquire() -> std::io::Result<Option<File>> {
    let executable = std::env::current_exe()?;
    let parent = local_app_data()?.join("Programs");
    let root = parent.join("Spencer Macro Utilities");
    let expected = root.join("Spencer-Macro-Utilities").join("Spencer-Macro-Utilities.exe");
    let same = executable.to_string_lossy().eq_ignore_ascii_case(&expected.to_string_lossy())
        || (expected.is_file() && expected.canonicalize()? == executable.canonicalize()?);
    if !same {
        return Ok(None);
    }
    let start = Instant::now();
    loop {
        match OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(parent.join(".smu-runtime.lock"))
        {
            Ok(file) => return Ok(Some(file)),
            Err(error)
                if error.raw_os_error() == Some(32) && start.elapsed() < Duration::from_secs(5) =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}
