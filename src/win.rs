//! Thin wrappers around the Windows API.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, SYSTEMTIME};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows_sys::Win32::Storage::FileSystem::{
    FileTimeToLocalFileTime, GetDiskFreeSpaceExW, GetLogicalDrives, GetVolumeInformationW,
    GetVolumePathNameW,
};
use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::Time::FileTimeToSystemTime;
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW,
    SHFileOperationW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn from_wide(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())])
}

#[derive(Clone)]
pub struct Drive {
    /// Such as `C:\`
    pub root: String,
    pub label: String,
    pub fs: String,
    pub total: u64,
    pub free: u64,
}

pub fn drives() -> Vec<Drive> {
    // SAFETY: takes no arguments.
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask >> i & 1 != 0)
        .filter_map(|i| {
            let root = format!("{}:\\", (b'A' + i) as char);
            let (label, fs) = volume_info(&root)?;
            let (mut free, mut total) = (0, 0);
            // SAFETY: the path is null-terminated and the outputs are valid.
            let ok =
                unsafe { GetDiskFreeSpaceExW(wide(&root).as_ptr(), null_mut(), &mut total, &mut free) };
            (ok != 0 && total > 0).then_some(Drive { root, label, fs, total, free })
        })
        .collect()
}

/// Label and file system name, or None if the drive is empty or unavailable.
fn volume_info(root: &str) -> Option<(String, String)> {
    let (mut label, mut fs) = ([0u16; 261], [0u16; 261]);
    // SAFETY: the path is null-terminated and both buffers are passed with their real lengths.
    let ok = unsafe {
        GetVolumeInformationW(
            wide(root).as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            null_mut(),
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    (ok != 0).then(|| (from_wide(&label), from_wide(&fs)))
}

pub fn file_system(path: &str) -> Option<String> {
    let mut mount = vec![0u16; path.len() + 262];
    // SAFETY: the path is null-terminated and the buffer is passed with its real length.
    let ok = unsafe { GetVolumePathNameW(wide(path).as_ptr(), mount.as_mut_ptr(), mount.len() as u32) };
    if ok == 0 {
        return None;
    }
    volume_info(&from_wide(&mount)).map(|v| v.1)
}

pub fn is_elevated() -> bool {
    // SAFETY: the token handle is checked before use and closed afterwards.
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let size = size_of::<TOKEN_ELEVATION>() as u32;
        let mut returned = 0;
        let ok = GetTokenInformation(token, TokenElevation, (&raw mut e).cast(), size, &mut returned);
        CloseHandle(token);
        ok != 0 && e.TokenIsElevated != 0
    }
}

/// Starts this program again with administrator rights. Returns false if the user says no.
pub fn relaunch_elevated(drive: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let args = format!("--drive {}", drive.trim_end_matches('\\'));
    // SAFETY: all strings are null-terminated and outlive the call.
    let r = unsafe {
        ShellExecuteW(
            null_mut(),
            wide("runas").as_ptr(),
            wide(exe).as_ptr(),
            wide(args).as_ptr(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    r as usize > 32
}

/// Lets command line mode print to the console it was started from.
pub fn attach_console() {
    // SAFETY: harmless if there is no parent console.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

pub fn show_in_explorer(path: &str) {
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{path}\"")).spawn();
}

/// Moves a file or folder to the Recycle Bin, or erases it for good if `permanent`.
pub fn delete(path: &str, permanent: bool) -> Result<(), String> {
    if path.encode_utf16().count() >= 260 {
        return Err("The path is too long for Windows to delete".into());
    }
    // Windows would silently turn such names into a different path, or treat them as wildcards.
    if !is_exact_path(path) || std::fs::symlink_metadata(path).is_err() {
        return Err("The item no longer exists or cannot be accessed".into());
    }
    let mut from = wide(path);
    from.push(0); // the list of paths ends with an extra null
    // SAFETY: an all-zero SHFILEOPSTRUCTW is valid.
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    // The app has already asked. When recycling, Windows still warns if an item does not fit
    // in the Recycle Bin and would be deleted permanently.
    op.fFlags = if permanent {
        FOF_NOCONFIRMATION
    } else {
        FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING
    } as u16;
    // SAFETY: `from` is double null-terminated and outlives the call.
    let code = unsafe { SHFileOperationW(&mut op) };
    if op.fAnyOperationsAborted != 0 {
        Err("Cancelled; some items may already be gone".into())
    } else if code != 0 {
        Err(format!("Windows could not delete it (code {code:#x})"))
    } else if std::fs::symlink_metadata(path).is_ok() {
        Err("The item is still there".into())
    } else {
        Ok(())
    }
}

/// Whether Windows takes every part of the path literally.
fn is_exact_path(path: &str) -> bool {
    !path.contains(['*', '?', '"', '<', '>', '|', '/', char::REPLACEMENT_CHARACTER])
        && !path.split('\\').any(|part| part.ends_with(['.', ' ']))
}

/// Formats a FILETIME as local `YYYY-MM-DD HH:MM`.
pub fn format_time(t: u64) -> String {
    if t == 0 {
        return String::new();
    }
    let utc = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    let mut local = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    // SAFETY: an all-zero SYSTEMTIME is valid, as are all pointers passed.
    let s = unsafe {
        let mut s: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToLocalFileTime(&utc, &mut local) == 0 || FileTimeToSystemTime(&local, &mut s) == 0 {
            return String::new();
        }
        s
    };
    format!("{:04}-{:02}-{:02} {:02}:{:02}", s.wYear, s.wMonth, s.wDay, s.wHour, s.wMinute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_paths_can_be_deleted() {
        assert!(is_exact_path("C:\\a b\\.git\\file.txt"));
        for p in ["C:\\a\\*", "C:\\a\\file.", "C:\\dir \\x", "C:\\a\\?", "C:\\\u{FFFD}"] {
            assert!(!is_exact_path(p), "{p}");
            assert!(delete(p, false).is_err());
            assert!(delete(p, true).is_err());
        }
    }

    #[test]
    fn permanent_delete_does_not_follow_links() {
        let dir = std::env::temp_dir().join(format!("driverviewer-delete-{}", std::process::id()));
        let (gone, keep) = (dir.join("gone"), dir.join("keep"));
        std::fs::create_dir_all(gone.join("sub")).unwrap();
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::write(gone.join("sub").join("a.txt"), "test").unwrap();
        std::fs::write(keep.join("b.txt"), "test").unwrap();
        let junction = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&gone.join("link"), &keep])
            .output()
            .unwrap();
        let linked = gone.join("link").join("b.txt").exists();
        let result = delete(gone.to_str().unwrap(), true);
        let (gone, kept) = (!gone.exists(), keep.join("b.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(junction.status.success() && linked);
        assert_eq!(result, Ok(()));
        assert!(gone);
        assert!(kept, "the target of a junction must survive");
    }

    /// Run with `cargo test -- --ignored`; leaves a small file in the Recycle Bin.
    #[test]
    #[ignore]
    fn recycles_folder() {
        let dir = std::env::temp_dir().join(format!("driverviewer-recycle-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("a.txt"), "test").unwrap();
        std::fs::write(dir.join("keep.txt"), "test").unwrap();
        let sub = dir.join("sub");
        let first = delete(sub.to_str().unwrap(), false);
        let again = delete(sub.to_str().unwrap(), false);
        let kept = dir.join("keep.txt").exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(first, Ok(()));
        assert!(again.is_err());
        assert!(kept);
    }

    #[test]
    fn formats_dates() {
        assert_eq!(format_time(0), "");
        // 2020-01-01 12:00 UTC is the same year everywhere
        assert!(format_time(132_223_536_000_000_000).starts_with("2020-01-0"));
    }

    #[test]
    fn finds_system_drive() {
        let root = format!("{}\\", std::env::var("SystemDrive").unwrap());
        assert!(drives().iter().any(|d| d.root == root && d.total > d.free));
        assert_eq!(file_system(&std::env::var("SystemRoot").unwrap()).as_deref(), Some("NTFS"));
    }
}
