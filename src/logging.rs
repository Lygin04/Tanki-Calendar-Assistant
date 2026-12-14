use anyhow::Result;
use chrono::{NaiveDate, Utc};
use std::{fs, path::Path};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{
    filter::LevelFilter,
    fmt::{self, time::ChronoUtc},
    layer::SubscriberExt,
    reload::{self, Handle},
    util::SubscriberInitExt,
};

pub fn init(
    directory: &Path,
    level: &str,
) -> Result<(
    WorkerGuard,
    Handle<LevelFilter, tracing_subscriber::Registry>,
)> {
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("calendar")
        .filename_suffix("log")
        .build(directory)?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let (filter, handle) = reload::Layer::new(level.parse::<LevelFilter>()?);
    tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_timer(ChronoUtc::rfc_3339())
                .with_ansi(false)
                .with_writer(writer),
        )
        .try_init()?;
    Ok((guard, handle))
}

pub fn prune(directory: &Path, retention_days: u64) -> std::io::Result<()> {
    let today = Utc::now().date_naive();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(date) = name
            .to_str()
            .and_then(|name| name.strip_prefix("calendar."))
            .and_then(|name| name.strip_suffix(".log"))
            .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        else {
            continue;
        };
        if today.signed_duration_since(date).num_days() >= retention_days as i64
            && entry.file_type()?.is_file()
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
