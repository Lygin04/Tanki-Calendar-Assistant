#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    tanki_calendar::app::entry()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("Tanki Calendar Assistant поддерживает Windows 10 и 11.");
    std::process::ExitCode::FAILURE
}
