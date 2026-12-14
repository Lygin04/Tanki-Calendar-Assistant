use super::wide;
use std::{
    ffi::{OsString, c_void},
    io,
    os::windows::ffi::OsStringExt,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR},
    System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW,
    },
};

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "TankiCalendarAssistant";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AutoStartStatus {
    Enabled,
    Disabled,
    DifferentExecutable,
    Unknown,
}

pub struct AutoStartService;

impl AutoStartService {
    pub fn status(executable: &Path) -> io::Result<AutoStartStatus> {
        Ok(match registry_string(HKEY_CURRENT_USER, KEY, NAME)? {
            None => AutoStartStatus::Disabled,
            Some(value) if value == command(executable) => AutoStartStatus::Enabled,
            Some(_) => AutoStartStatus::DifferentExecutable,
        })
    }

    pub fn set(executable: &Path, enabled: bool) -> io::Result<()> {
        let key = wide(KEY);
        let name = wide(NAME);
        let command = wide(command(executable));
        let mut handle = null_mut();
        // All input strings are NUL-terminated and the key is closed on every return path.
        let result = unsafe {
            check(RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                0,
                null(),
                0,
                KEY_SET_VALUE,
                null(),
                &mut handle,
                null_mut(),
            ))?;
            let result = if enabled {
                RegSetValueExW(
                    handle,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    command.as_ptr().cast(),
                    std::mem::size_of_val(command.as_slice()) as u32,
                )
            } else {
                RegDeleteValueW(handle, name.as_ptr())
            };
            RegCloseKey(handle);
            result
        };
        if !enabled && missing(result) {
            Ok(())
        } else {
            check(result)
        }
    }
}

fn command(executable: &Path) -> OsString {
    let mut command = OsString::from("\"");
    command.push(executable);
    command.push("\"");
    command
}

pub(super) fn registry_string(root: HKEY, key: &str, name: &str) -> io::Result<Option<OsString>> {
    let key = wide(key);
    let name = wide(name);
    let mut bytes = 0;
    // First request the size. RegGetValueW checks the size again on the read.
    let result = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut bytes,
        )
    };
    if missing(result) {
        return Ok(None);
    }
    check(result)?;
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    let result = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr().cast::<c_void>(),
            &mut bytes,
        )
    };
    if missing(result) {
        return Ok(None);
    }
    check(result)?;
    let length = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Ok(Some(OsString::from_wide(&buffer[..length])))
}

fn missing(code: WIN32_ERROR) -> bool {
    matches!(code, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
}

fn check(code: WIN32_ERROR) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_command_quotes_spaces_and_preserves_cyrillic() {
        let path = Path::new(r"C:\Игры и утилиты\tanki-calendar.exe");
        assert_eq!(command(path), r#""C:\Игры и утилиты\tanki-calendar.exe""#);
    }
}
