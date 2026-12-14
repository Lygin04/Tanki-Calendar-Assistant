use std::{io, sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::config::Settings;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Running {
    pub launcher: bool,
    pub game: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameEvent {
    LauncherStarted,
    LauncherExited,
    GameStarted,
    GameExited,
}

impl Running {
    pub fn observe_name(&mut self, process: &str, config: &MonitorConfig) {
        let matches = |name: &String| {
            process.eq_ignore_ascii_case(name)
                || (!name.is_ascii() && process.to_lowercase() == name.to_lowercase())
        };
        self.launcher |= config.launcher.iter().any(matches);
        self.game |= config.game.iter().any(matches);
    }

    pub fn transitions(self, next: Self) -> [Option<GameEvent>; 2] {
        let launcher = match (self.launcher, next.launcher) {
            (false, true) => Some(GameEvent::LauncherStarted),
            (true, false) => Some(GameEvent::LauncherExited),
            _ => None,
        };
        let game = match (self.game, next.game) {
            (false, true) => Some(GameEvent::GameStarted),
            (true, false) => Some(GameEvent::GameExited),
            _ => None,
        };
        [launcher, game]
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct MonitorConfig {
    pub interval: Duration,
    pub enabled: bool,
    pub launcher: Vec<String>,
    pub game: Vec<String>,
}

impl From<&Settings> for MonitorConfig {
    fn from(settings: &Settings) -> Self {
        Self {
            interval: Duration::from_secs(settings.process_check_interval_seconds),
            enabled: settings.monitoring_enabled
                && settings.claim_mode == crate::config::ClaimMode::ManualConfirmation,
            launcher: settings.launcher_process_names.clone(),
            game: settings.game_process_names.clone(),
        }
    }
}

pub struct GameMonitorService;

impl GameMonitorService {
    pub async fn run(
        mut config: watch::Receiver<MonitorConfig>,
        cancel: CancellationToken,
        scan: impl Fn(&MonitorConfig) -> io::Result<Running> + Send + Sync + 'static,
        mut publish: impl FnMut(Option<Running>),
    ) -> Result<(), tokio::task::JoinError> {
        let scan = Arc::new(scan);
        let mut last = None;
        let mut scan_failed = false;
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let current = config.borrow_and_update().clone();
            let MonitorConfig {
                enabled, interval, ..
            } = current;
            if enabled {
                let scanner = Arc::clone(&scan);
                let result = tokio::task::spawn_blocking(move || scanner(&current)).await?;
                let next = match result {
                    Ok(running) => {
                        scan_failed = false;
                        Some(running)
                    }
                    Err(error) => {
                        if !scan_failed {
                            tracing::warn!(%error, "не удалось прочитать список процессов");
                            scan_failed = true;
                        }
                        None
                    }
                };
                if last != next {
                    last = next;
                    publish(next);
                }
            } else if last.take().is_some() {
                publish(None);
            }
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                result = config.changed() => if result.is_err() { return Ok(()) },
                () = tokio::time::sleep(interval), if enabled => {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_start_and_exit_without_repeating_events() {
        let mut config = MonitorConfig::from(&Settings::default());
        config.launcher = vec!["launcher.exe".into()];
        config.game = vec!["клиент.exe".into()];
        let mut both = Running::default();
        for name in ["LAUNCHER.EXE", "КЛИЕНТ.EXE", "клиент.exe"] {
            both.observe_name(name, &config);
        }
        assert_eq!(
            Running::default().transitions(both),
            [
                Some(GameEvent::LauncherStarted),
                Some(GameEvent::GameStarted)
            ]
        );
        assert_eq!(both.transitions(both), [None, None]);
        let mut game_only = Running::default();
        for name in ["notlauncher.exe", "клиент.exe"] {
            game_only.observe_name(name, &config);
        }
        assert_eq!(
            both.transitions(game_only),
            [Some(GameEvent::LauncherExited), None]
        );
        assert_eq!(
            game_only.transitions(Running::default()),
            [None, Some(GameEvent::GameExited)]
        );
    }

    #[tokio::test]
    async fn cancellation_wakes_a_paused_monitor() {
        let mut settings = Settings::default();
        settings.claim_mode = crate::config::ClaimMode::ManualConfirmation;
        settings.monitoring_enabled = false;
        let (_tx, rx) = watch::channel(MonitorConfig::from(&settings));
        let cancel = CancellationToken::new();
        let monitor = tokio::spawn(GameMonitorService::run(
            rx,
            cancel.clone(),
            |_| panic!("monitor is paused"),
            |_| panic!("no snapshot is expected"),
        ));
        tokio::task::yield_now().await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn publishes_start_and_exit_from_distinct_snapshots() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut settings = Settings::default();
        settings.claim_mode = crate::config::ClaimMode::ManualConfirmation;
        settings.process_check_interval_seconds = 600;
        let config = MonitorConfig::from(&settings);
        let (config_tx, config_rx) = watch::channel(config.clone());
        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let scans = AtomicUsize::new(0);
        let monitor = tokio::spawn(GameMonitorService::run(
            config_rx,
            cancel.clone(),
            move |_| {
                Ok(Running {
                    launcher: false,
                    game: scans.fetch_add(1, Ordering::Relaxed) == 0,
                })
            },
            move |running| {
                let _ = events_tx.send(running);
            },
        ));
        let started = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap();
        assert_eq!(
            started,
            Some(Some(Running {
                launcher: false,
                game: true
            }))
        );
        config_tx.send(config).unwrap();
        let exited = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .unwrap();
        assert_eq!(exited, Some(Some(Running::default())));
        cancel.cancel();
        monitor.await.unwrap().unwrap();
    }

    #[test]
    fn automatic_mode_checks_at_app_start_even_with_legacy_game_only_settings() {
        let mut settings = Settings::default();
        settings.check_on_application_start = false;
        assert!(settings.check_at_start());
        assert!(!MonitorConfig::from(&settings).enabled);
        settings.monitoring_enabled = false;
        assert!(!settings.check_at_start());
        settings.monitoring_enabled = true;
        settings.claim_mode = crate::config::ClaimMode::ManualConfirmation;
        assert!(!settings.check_at_start());
        assert!(MonitorConfig::from(&settings).enabled);
    }
}
