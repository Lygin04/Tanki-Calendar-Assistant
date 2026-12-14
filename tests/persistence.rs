use tanki_calendar::{
    calendar::{
        AuthenticationStatus, CalendarError, CalendarService, CalendarStatus, ManualOutcome,
        Observation,
    },
    config::{ConfigService, Settings, StorageError},
};
use tempfile::tempdir;

fn paths(root: &std::path::Path) -> ConfigService {
    ConfigService {
        settings_path: root.join("config.json"),
        state_path: root.join("state.json"),
        browser_dir: root.join("browser-profile"),
        logs_dir: root.join("logs"),
    }
}

#[test]
fn create_validate_replace_and_preserve_unknown_settings() {
    let dir = tempdir().unwrap();
    let config = paths(dir.path());
    let (defaults, recovered) = config.load().unwrap();
    assert!(!recovered);
    assert_eq!(defaults.process_check_interval_seconds, 5);
    std::fs::write(&config.settings_path, br#"{"future_setting":42}"#).unwrap();
    let mut settings = config.reload().unwrap();
    settings.process_check_interval_seconds = 0;
    assert!(matches!(
        config.save(&settings),
        Err(StorageError::Invalid("process_check_interval_seconds"))
    ));
    settings.process_check_interval_seconds = 20;
    settings.launcher_process_names = vec!["custom.exe".into()];
    config.save(&settings).unwrap();
    let saved = std::fs::read_to_string(&config.settings_path).unwrap();
    assert!(saved.contains("\"future_setting\": 42"));
    let settings = config.reload().unwrap();
    assert_eq!(settings.process_check_interval_seconds, 20);
    assert_eq!(settings.launcher_process_names, ["custom.exe"]);
}

#[test]
fn corrupt_startup_file_is_backed_up_before_defaults_replace_it() {
    let dir = tempdir().unwrap();
    let config = paths(dir.path());
    std::fs::write(&config.settings_path, b"{broken").unwrap();
    assert!(matches!(config.reload(), Err(StorageError::Json { .. })));
    assert_eq!(std::fs::read(&config.settings_path).unwrap(), b"{broken");
    let (_, recovered): (Settings, _) = config.load().unwrap();
    assert!(recovered);
    let backup = std::fs::read_dir(dir.path())
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("damaged-"))
        .unwrap();
    assert_eq!(std::fs::read(backup.path()).unwrap(), b"{broken");
    assert!(config.reload().is_ok());
}

#[test]
fn calendar_persists_confirmation_and_handles_expired_authentication() {
    let dir = tempdir().unwrap();
    let path = paths(dir.path()).state_path;
    let day = "2026-12-12".parse().unwrap();
    let tomorrow = "2026-12-13".parse().unwrap();
    let (mut service, _) = CalendarService::load(path.clone()).unwrap();
    let claimed = Observation::Reward(ManualOutcome::Claimed);
    assert!(matches!(
        service.observe(day, claimed),
        Err(CalendarError::ReviewRequired)
    ));
    assert!(service.remind(day).unwrap());
    assert!(!service.remind(day).unwrap());
    service.opened(day);
    assert!(service.observe(day, Observation::SignInRequired).unwrap());
    assert_eq!(service.status(day), CalendarStatus::AuthenticationRequired);
    assert!(service.observe(day, Observation::SignedIn).unwrap());
    assert_eq!(service.auth_status(), AuthenticationStatus::ConfirmedByUser);
    assert!(
        service
            .observe(day, Observation::Reward(ManualOutcome::Available))
            .unwrap()
    );
    assert_eq!(service.status(day), CalendarStatus::Available);
    assert!(service.observe(day, claimed).unwrap());
    assert!(!service.observe(day, claimed).unwrap());
    assert!(service.observe(day, Observation::SignInRequired).unwrap());
    assert!(!service.remind(day).unwrap());
    assert!(
        !service
            .observe(day, Observation::Reward(ManualOutcome::AlreadyClaimed))
            .unwrap()
    );
    assert_eq!(service.auth_status(), AuthenticationStatus::ConfirmedByUser);
    let (mut restored, _) = CalendarService::load(path).unwrap();
    assert_eq!(restored.status(day), CalendarStatus::Claimed);
    assert!(!restored.remind(day).unwrap());
    assert_eq!(restored.status(tomorrow), CalendarStatus::Unknown);
    assert!(restored.remind(tomorrow).unwrap());
    restored.forget_session().unwrap();
    assert_eq!(restored.auth_status(), AuthenticationStatus::Unknown);
    assert_eq!(restored.status(day), CalendarStatus::Unknown);
}

#[test]
fn confirmed_reward_suppresses_reminders_even_when_sign_in_expires() {
    let dir = tempdir().unwrap();
    let (mut service, _) = CalendarService::load(paths(dir.path()).state_path).unwrap();
    let day = "2026-12-12".parse().unwrap();
    service.opened(day);
    service
        .observe(day, Observation::Reward(ManualOutcome::Claimed))
        .unwrap();
    service.observe(day, Observation::SignInRequired).unwrap();
    assert_eq!(service.status(day), CalendarStatus::AuthenticationRequired);
    assert!(!service.remind(day).unwrap());
}
