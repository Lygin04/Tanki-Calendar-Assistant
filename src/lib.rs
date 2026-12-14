pub mod calendar;
pub mod config;
pub mod game_monitor;
pub mod http;
pub mod logging;

#[cfg(windows)]
pub mod app;
#[cfg(windows)]
mod auto_calendar;
#[cfg(windows)]
mod windows;
