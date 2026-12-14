use crate::config::{StorageError, load_or_recover, save_json};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};
use thiserror::Error;

// 03:00 in Moscow (UTC+3) is midnight UTC.
pub fn game_day(now: DateTime<Utc>) -> NaiveDate {
    now.date_naive()
}

pub fn until_next_game_day(now: DateTime<Utc>) -> Duration {
    Duration::from_secs(86_400 - now.timestamp().rem_euclid(86_400) as u64).saturating_sub(
        Duration::from_nanos(u64::from(now.timestamp_subsec_nanos())),
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CalendarStatus {
    #[default]
    Unknown,
    Available,
    AlreadyClaimed,
    Claimed,
    Unavailable,
    AuthenticationRequired,
    NetworkError,
    ServiceError,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthenticationStatus {
    #[default]
    Unknown,
    Required,
    ConfirmedByUser,
    ConfirmedBySite,
}

impl AuthenticationStatus {
    pub fn is_signed_in(self) -> bool {
        matches!(self, Self::ConfirmedByUser | Self::ConfirmedBySite)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManualOutcome {
    Available,
    AlreadyClaimed,
    Claimed,
    Unavailable,
}

impl From<ManualOutcome> for CalendarStatus {
    fn from(outcome: ManualOutcome) -> Self {
        match outcome {
            ManualOutcome::Available => Self::Available,
            ManualOutcome::AlreadyClaimed => Self::AlreadyClaimed,
            ManualOutcome::Claimed => Self::Claimed,
            ManualOutcome::Unavailable => Self::Unavailable,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    SignedIn,
    SignInRequired,
    Reward(ManualOutcome),
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct SavedState {
    authentication: AuthenticationStatus,
    last_review: Option<Review>,
    last_reminder_day: Option<NaiveDate>,
    automatic_attempt: Option<Attempt>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Attempt {
    day: NaiveDate,
    reward: u8,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Review {
    day: NaiveDate,
    outcome: ManualOutcome,
}

#[derive(Debug, Error)]
pub enum CalendarError {
    #[error("сначала откройте календарь для текущего игрового дня")]
    ReviewRequired,
    #[error(transparent)]
    Storage(#[from] StorageError),
}

pub struct CalendarService {
    path: PathBuf,
    saved: SavedState,
    opened_day: Option<NaiveDate>,
}

impl CalendarService {
    pub fn load(path: PathBuf) -> Result<(Self, bool), StorageError> {
        let (saved, recovered) = load_or_recover(&path, |_| Ok(()))?;
        Ok((
            Self {
                path,
                saved,
                opened_day: None,
            },
            recovered,
        ))
    }

    pub fn auth_status(&self) -> AuthenticationStatus {
        self.saved.authentication
    }

    #[cfg(windows)]
    pub(crate) fn confirm_site_login(&mut self) -> Result<bool, StorageError> {
        if self.auth_status() == AuthenticationStatus::ConfirmedBySite {
            return Ok(false);
        }
        self.commit(SavedState {
            authentication: AuthenticationStatus::ConfirmedBySite,
            ..self.saved.clone()
        })?;
        Ok(true)
    }

    #[cfg(windows)]
    pub(crate) fn confirmed(&self, day: NaiveDate) -> bool {
        matches!(
            self.recorded_reward(day),
            CalendarStatus::Claimed | CalendarStatus::AlreadyClaimed
        )
    }

    #[cfg(windows)]
    pub(crate) fn automatic_attempt(&self, day: NaiveDate) -> Option<u8> {
        self.saved
            .automatic_attempt
            .filter(|attempt| attempt.day == day)
            .map(|attempt| attempt.reward)
    }

    #[cfg(windows)]
    pub(crate) fn reserve_automatic_attempt(
        &mut self,
        day: NaiveDate,
        reward: u8,
    ) -> Result<bool, StorageError> {
        if self.automatic_attempt(day).is_some() || self.confirmed(day) {
            return Ok(false);
        }
        self.commit(SavedState {
            automatic_attempt: Some(Attempt { day, reward }),
            ..self.saved.clone()
        })?;
        Ok(true)
    }

    #[cfg(windows)]
    pub(crate) fn discard_unstarted_attempt(&mut self) -> Result<(), StorageError> {
        self.commit(SavedState {
            automatic_attempt: None,
            ..self.saved.clone()
        })
    }

    #[cfg(windows)]
    pub(crate) fn observe_site(
        &mut self,
        day: NaiveDate,
        outcome: Option<ManualOutcome>,
    ) -> Result<bool, StorageError> {
        let authentication = if outcome.is_some() {
            AuthenticationStatus::ConfirmedBySite
        } else {
            AuthenticationStatus::Required
        };
        let changed =
            outcome.is_some_and(|result| CalendarStatus::from(result) != self.recorded_reward(day));
        if changed || authentication != self.saved.authentication {
            let last_review = if changed {
                outcome.map(|outcome| Review { day, outcome })
            } else {
                self.saved.last_review
            };
            self.commit(SavedState {
                authentication,
                last_review,
                ..self.saved.clone()
            })?;
        }
        Ok(changed)
    }

    pub fn status(&self, day: NaiveDate) -> CalendarStatus {
        if self.auth_status() == AuthenticationStatus::Required {
            return CalendarStatus::AuthenticationRequired;
        }
        self.recorded_reward(day)
    }

    fn recorded_reward(&self, day: NaiveDate) -> CalendarStatus {
        self.saved
            .last_review
            .filter(|review| review.day == day)
            .map_or(CalendarStatus::Unknown, |review| review.outcome.into())
    }

    pub fn can_record(&self, day: NaiveDate) -> bool {
        self.opened_day == Some(day)
    }

    pub fn opened(&mut self, day: NaiveDate) {
        self.opened_day = Some(day);
    }

    pub fn remind(&mut self, day: NaiveDate) -> Result<bool, StorageError> {
        if matches!(
            self.recorded_reward(day),
            CalendarStatus::Claimed | CalendarStatus::AlreadyClaimed
        ) || self.saved.last_reminder_day == Some(day)
        {
            return Ok(false);
        }
        self.commit(SavedState {
            last_reminder_day: Some(day),
            ..self.saved.clone()
        })?;
        Ok(true)
    }

    pub fn observe(
        &mut self,
        day: NaiveDate,
        observation: Observation,
    ) -> Result<bool, CalendarError> {
        if !self.can_record(day) {
            return Err(CalendarError::ReviewRequired);
        }
        let mut next = self.saved.clone();
        match observation {
            Observation::SignedIn => next.authentication = AuthenticationStatus::ConfirmedByUser,
            Observation::SignInRequired => next.authentication = AuthenticationStatus::Required,
            Observation::Reward(outcome) => {
                next.authentication = AuthenticationStatus::ConfirmedByUser;
                let previous = self.recorded_reward(day);
                let repeated_confirmation = matches!(
                    previous,
                    CalendarStatus::Claimed | CalendarStatus::AlreadyClaimed
                ) && matches!(
                    outcome,
                    ManualOutcome::Claimed | ManualOutcome::AlreadyClaimed
                );
                if repeated_confirmation || previous == outcome.into() {
                    if next.authentication != self.saved.authentication {
                        self.commit(next)?;
                    }
                    return Ok(false);
                }
                next.last_review = Some(Review { day, outcome });
            }
        }
        if !matches!(observation, Observation::Reward(_))
            && next.authentication == self.saved.authentication
        {
            return Ok(false);
        }
        self.commit(next)?;
        Ok(true)
    }

    pub fn forget_session(&mut self) -> Result<(), StorageError> {
        self.opened_day = None;
        self.saved = SavedState::default();
        save_json(&self.path, &self.saved)
    }

    fn commit(&mut self, next: SavedState) -> Result<(), StorageError> {
        save_json(&self.path, &next)?;
        self.saved = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_day_changes_at_three_in_moscow() {
        let before = "2026-12-12T02:59:59.500+03:00"
            .parse::<DateTime<Utc>>()
            .unwrap();
        let after = "2026-12-12T03:00:00+03:00"
            .parse::<DateTime<Utc>>()
            .unwrap();
        assert_eq!(
            game_day(before),
            NaiveDate::from_ymd_opt(2026, 12, 11).unwrap()
        );
        assert_eq!(
            game_day(after),
            NaiveDate::from_ymd_opt(2026, 12, 12).unwrap()
        );
        assert_eq!(until_next_game_day(before), Duration::from_millis(500));
        assert_eq!(until_next_game_day(after), Duration::from_secs(86_400));
    }
}
