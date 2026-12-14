use super::owned;
use crate::game_monitor::{MonitorConfig, Running};
use std::{io, mem::size_of, os::windows::io::AsRawHandle};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE},
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    },
};

pub fn scan(config: &MonitorConfig) -> io::Result<Running> {
    let mut running = Running::default();
    if config.launcher.is_empty() && config.game.is_empty() {
        return Ok(running);
    }
    // TH32CS_SNAPPROCESS exposes names without opening any of the listed processes.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = owned(snapshot)?;
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut has_entry = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while has_entry != 0 {
        let length = entry
            .szExeFile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..length]);
        running.observe_name(&name, config);
        if (running.launcher || config.launcher.is_empty())
            && (running.game || config.game.is_empty())
        {
            return Ok(running);
        }
        has_entry = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
        Ok(running)
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn snapshot_detects_the_already_running_test_process() {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy().to_string();
        let config = MonitorConfig {
            interval: Duration::from_secs(5),
            enabled: true,
            launcher: Vec::new(),
            game: vec![name],
        };
        assert_eq!(
            scan(&config).unwrap(),
            Running {
                launcher: false,
                game: true
            }
        );
    }
}
