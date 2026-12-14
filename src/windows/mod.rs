pub mod authentication_service;
pub mod autostart_service;
pub(crate) mod cdp;
pub mod notification_service;
pub mod process_snapshot;
pub mod tray;

use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
    System::Threading::CreateMutexW,
    UI::{
        Shell::ShellExecuteW,
        WindowsAndMessaging::{
            MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW, SW_SHOWNORMAL,
        },
    },
};

pub const APP_TITLE: &str = "Tanki Calendar Assistant";

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        // The caller supplies a newly created, successful Win32 handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

pub fn acquire_instance(profile: &Path) -> io::Result<Option<OwnedHandle>> {
    // FNV-1a keeps the name stable across compiler versions.
    let profile = profile.as_os_str().to_string_lossy().to_lowercase();
    let mut hash = 0xcbf29ce484222325u64;
    for byte in profile.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let name = wide(format!("Global\\TankiCalendarAssistant.{hash:016x}"));
    // Both calls must run together because GetLastError is thread-local.
    let (handle, error) = unsafe {
        let handle = CreateMutexW(null(), 0, name.as_ptr());
        (handle, GetLastError())
    };
    let handle = owned(handle)?;
    Ok((error != ERROR_ALREADY_EXISTS).then_some(handle))
}

pub fn shell_open(path: &Path) -> io::Result<()> {
    let verb = wide("open");
    let path = wide(path);
    // ShellExecuteW copies its NUL-terminated arguments before returning.
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ShellExecuteW: {}",
            result as isize
        )))
    }
}

pub fn message(text: &str, error: bool) {
    let title = wide(APP_TITLE);
    let text = wide(text);
    unsafe {
        MessageBoxW(
            null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK
                | if error {
                    MB_ICONERROR
                } else {
                    MB_ICONINFORMATION
                },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_mutex_excludes_another_worker_for_the_same_profile() {
        let directory = tempfile::tempdir().unwrap();
        let owner = acquire_instance(directory.path()).unwrap().unwrap();
        let path = directory.path().to_owned();
        let contender = std::thread::spawn(move || acquire_instance(&path).unwrap().is_none());
        assert!(contender.join().unwrap());
        drop(owner);
        assert!(acquire_instance(directory.path()).unwrap().is_some());
    }
}
