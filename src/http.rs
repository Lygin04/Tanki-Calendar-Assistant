//! Read-only HTTP transport for documented calendar methods once approved.
use reqwest::{Client, Response, StatusCode, Url, header::RETRY_AFTER};
use std::time::{Duration, SystemTime};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum ReadError {
    #[error("запрос отменён")]
    Cancelled,
    #[error("необходима авторизация")]
    AuthenticationRequired,
    #[error("сетевая ошибка")]
    Network,
    #[error("HTTP {0}")]
    Http(StatusCode),
}

pub struct ReadClient {
    client: Client,
    attempts: u8,
}

impl ReadClient {
    pub fn new(timeout: Duration, attempts: u8) -> Result<Self, ReadError> {
        let client = Client::builder()
            .timeout(timeout)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| ReadError::Network)?;
        Ok(Self {
            client,
            attempts: attempts.clamp(1, 8),
        })
    }

    pub async fn get(&self, url: &Url, cancel: &CancellationToken) -> Result<Response, ReadError> {
        for attempt in 0..self.attempts {
            let response = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ReadError::Cancelled),
                response = self.client.get(url.clone()).send() => response,
            };
            let backoff = Duration::from_secs(1 << attempt);
            let (error, delay) = match response {
                Ok(response) => match response.status() {
                    status if status.is_success() => return Ok(response),
                    StatusCode::UNAUTHORIZED => {
                        return Err(ReadError::AuthenticationRequired);
                    }
                    status @ (StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::REQUEST_TIMEOUT
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
                    | StatusCode::INTERNAL_SERVER_ERROR) => {
                        let delay = response
                            .headers()
                            .get(RETRY_AFTER)
                            .and_then(|header| header.to_str().ok())
                            .and_then(|value| retry_after(value, SystemTime::now()))
                            .map_or(backoff, |server| server.max(backoff));
                        (ReadError::Http(status), delay)
                    }
                    status => return Err(ReadError::Http(status)),
                },
                Err(error) if error.is_timeout() || error.is_connect() => {
                    (ReadError::Network, backoff)
                }
                Err(_) => return Err(ReadError::Network),
            };
            if attempt + 1 == self.attempts || delay > Duration::from_secs(120) {
                return Err(error);
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ReadError::Cancelled),
                () = tokio::time::sleep(delay) => {},
            }
        }
        Err(ReadError::Network)
    }
}

pub fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    value
        .trim()
        .parse()
        .map(Duration::from_secs)
        .ok()
        .or_else(|| {
            let at = httpdate::parse_http_date(value).ok()?;
            Some(at.duration_since(now).unwrap_or_default())
        })
}
