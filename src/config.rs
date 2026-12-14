use directories::ProjectDirs;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use thiserror::Error;
use tracing_subscriber::filter::LevelFilter;

pub const CALENDAR_URL: &str = "https://tanki.su/ru/daily-check-in/";
pub const SIGN_IN_URL: &str = "https://lesta.ru/id/signin/";
pub const CALENDAR_LOGIN_URL: &str = "https://tanki.su/auth/oid/new/?next=/ru/daily-check-in/";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub autostart: bool,
    pub notifications_enabled: bool,
    pub monitoring_enabled: bool,
    pub process_check_interval_seconds: u64,
    pub request_timeout_seconds: u64,
    pub max_retry_attempts: u8,
    pub check_on_launcher_start: bool,
    pub check_on_game_start: bool,
    pub check_on_application_start: bool,
    pub claim_mode: ClaimMode,
    pub browser_headless: bool,
    pub launcher_process_names: Vec<String>,
    pub game_process_names: Vec<String>,
    pub calendar_url: String,
    pub log_level: String,
    pub log_retention_days: u64,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClaimMode {
    ManualConfirmation,
    Automatic,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            autostart: false,
            notifications_enabled: true,
            monitoring_enabled: true,
            process_check_interval_seconds: 5,
            request_timeout_seconds: 15,
            max_retry_attempts: 3,
            check_on_launcher_start: true,
            check_on_game_start: true,
            check_on_application_start: true,
            claim_mode: ClaimMode::Automatic,
            browser_headless: true,
            launcher_process_names: vec!["lesta_game_center.exe".into(), "lgc.exe".into()],
            game_process_names: vec!["WorldOfTanks.exe".into()],
            calendar_url: CALENDAR_URL.into(),
            log_level: "info".into(),
            log_retention_days: 14,
            extra: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn check_at_start(&self) -> bool {
        self.monitoring_enabled
            && (self.claim_mode == ClaimMode::Automatic || self.check_on_application_start)
    }

    pub fn validate(&self) -> Result<(), StorageError> {
        for (valid, field) in [
            (
                (1..=600).contains(&self.process_check_interval_seconds),
                "process_check_interval_seconds",
            ),
            (
                (1..=120).contains(&self.request_timeout_seconds),
                "request_timeout_seconds",
            ),
            (
                (1..=8).contains(&self.max_retry_attempts),
                "max_retry_attempts",
            ),
            (
                (1..=365).contains(&self.log_retention_days),
                "log_retention_days",
            ),
            (self.log_level.parse::<LevelFilter>().is_ok(), "log_level"),
            (self.calendar_url == CALENDAR_URL, "calendar_url"),
        ] {
            if !valid {
                return Err(StorageError::Invalid(field));
            }
        }
        for (field, names) in [
            ("launcher_process_names", &self.launcher_process_names),
            ("game_process_names", &self.game_process_names),
        ] {
            if names.iter().any(|name| {
                name.trim() != name
                    || name
                        .chars()
                        .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
                    || !name.to_ascii_lowercase().ends_with(".exe")
                    || name.len() <= 4
            }) {
                return Err(StorageError::Invalid(field));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("ошибка ввода-вывода ({0})")]
    Io(#[from] io::Error),
    #[error("ошибка формата JSON в строке {line}, столбце {column}")]
    Json { line: usize, column: usize },
    #[error("недопустимое значение поля {0}")]
    Invalid(&'static str),
    #[error("системный каталог пользователя недоступен")]
    NoProjectDirectory,
}

impl From<serde_json::Error> for StorageError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json {
            line: error.line(),
            column: error.column(),
        }
    }
}

pub struct ConfigService {
    pub settings_path: PathBuf,
    pub state_path: PathBuf,
    pub browser_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl ConfigService {
    pub fn discover() -> Result<Self, StorageError> {
        let project = ProjectDirs::from("", "", "TankiCalendarAssistant")
            .ok_or(StorageError::NoProjectDirectory)?;
        let data = project.data_local_dir();
        Ok(Self {
            settings_path: project.config_dir().join("config.json"),
            state_path: data.join("state.json"),
            browser_dir: data.join("browser-profile"),
            logs_dir: data.join("logs"),
        })
    }

    pub fn load(&self) -> Result<(Settings, bool), StorageError> {
        load_or_recover(&self.settings_path, Settings::validate)
    }

    pub fn reload(&self) -> Result<Settings, StorageError> {
        let settings: Settings = read_json(&self.settings_path)?;
        settings.validate()?;
        Ok(settings)
    }

    pub fn save(&self, settings: &Settings) -> Result<(), StorageError> {
        settings.validate()?;
        save_json(&self.settings_path, settings)
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, StorageError> {
    Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
}

pub fn load_or_recover<T: Default + DeserializeOwned + Serialize>(
    path: &Path,
    validate: impl FnOnce(&T) -> Result<(), StorageError>,
) -> Result<(T, bool), StorageError> {
    let recovered = match read_json(path).and_then(|value| {
        validate(&value)?;
        Ok(value)
    }) {
        Ok(value) => return Ok((value, false)),
        Err(StorageError::Io(error)) if error.kind() == io::ErrorKind::NotFound => false,
        Err(StorageError::Json { .. } | StorageError::Invalid(_)) => {
            let backup = tempfile::Builder::new()
                .prefix("damaged-")
                .suffix(".json")
                .tempfile_in(parent(path)?)?;
            fs::copy(path, backup.path())?;
            backup.keep().map_err(|error| error.error)?;
            true
        }
        Err(error) => return Err(error),
    };
    let value = T::default();
    save_json(path, &value)?;
    Ok((value, recovered))
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "требуется путь к каталогу"))
}

pub fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<(), StorageError> {
    let parent = parent(path)?;
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), value)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}
