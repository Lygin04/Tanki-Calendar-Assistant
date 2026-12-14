use crate::{
    calendar::{CalendarService, ManualOutcome, game_day, until_next_game_day},
    config::Settings,
    windows::{
        authentication_service::{AuthenticationService, BrowserError},
        cdp::{Cdp, CdpError, Endpoint},
    },
};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use std::{path::Path, time::Duration};
use thiserror::Error;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

const PAGE_STATE: &str = r#"
    location.origin === 'https://tanki.su' &&
    location.pathname === '/ru/daily-check-in/' &&
    typeof window.is_auth_user === 'function'
        ? Boolean(window.is_auth_user()) : null
"#;

#[derive(Debug, Error)]
pub enum AutoError {
    #[error(transparent)]
    Browser(#[from] BrowserError),
    #[error(transparent)]
    Site(#[from] CdpError),
    #[error(transparent)]
    Storage(#[from] crate::config::StorageError),
    #[error("структура ответа или страницы табеля изменилась")]
    Unexpected,
    #[error("игровой день сменился во время проверки")]
    DifferentDay,
    #[error("сайт или браузер не ответил вовремя")]
    Timeout,
    #[error("проверка отменена")]
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AutoResult {
    Observed(ManualOutcome),
    SignInRequired,
    PendingVerification,
}

pub fn check(
    auth: &mut AuthenticationService,
    calendar: &mut CalendarService,
    settings: &Settings,
    day: NaiveDate,
    cancel: &CancellationToken,
    manual: bool,
) -> Result<AutoResult, AutoError> {
    if cancel.is_cancelled() {
        return Err(AutoError::Cancelled);
    }
    let open_window = if manual {
        auth.interactive_marker()
            .map_err(BrowserError::from)?
            .map(Path::to_owned)
    } else {
        None
    };
    let borrowed = open_window.is_some();
    let marker = match open_window {
        Some(marker) => marker,
        None => auth.start_automation(settings.browser_headless)?,
    };
    let runtime = tokio::runtime::Handle::current();
    let deadline = Duration::from_secs(settings.request_timeout_seconds);
    let result = runtime.block_on(async {
        let mut browser = interrupt(deadline, cancel, connect(&marker)).await?;
        let result = check_with_recovery(&mut browser, calendar, day, deadline, cancel).await;
        if borrowed {
            let _ = timeout(Duration::from_secs(2), browser.close_tab()).await;
        } else {
            let _ = timeout(Duration::from_secs(2), browser.close()).await;
        }
        result
    });
    if !borrowed && let Err(error) = auth.close() {
        tracing::warn!(%error, "закрытие браузера после автоотметки");
    }
    match result {
        Err(AutoError::Site(CdpError::Http(401))) => Ok(AutoResult::SignInRequired),
        value => value,
    }
}

async fn check_with_recovery(
    browser: &mut Cdp,
    calendar: &mut CalendarService,
    day: NaiveDate,
    deadline: Duration,
    cancel: &CancellationToken,
) -> Result<AutoResult, AutoError> {
    match transaction(browser, calendar, day, deadline, cancel).await {
        Ok(AutoResult::SignInRequired) | Err(AutoError::Site(CdpError::Http(401))) => {}
        other => return other,
    }
    // Let the official sign-in page reuse the profile's existing Lesta session once.
    let restored = interrupt(deadline, cancel, async {
        Ok(browser.finish_sign_in(PAGE_STATE).await?)
    })
    .await;
    match restored {
        Ok(true) => {
            // A reservation made before losing access limits this retry to verification.
            transaction(browser, calendar, day, deadline, cancel).await
        }
        Ok(false) | Err(AutoError::Timeout) => Ok(AutoResult::SignInRequired),
        Err(error) => Err(error),
    }
}

async fn connect(marker: &Path) -> Result<Cdp, AutoError> {
    loop {
        if let Some((port, path)) = debug_endpoint(marker)? {
            return Ok(Cdp::connect(port, &path).await?);
        }
        sleep(Duration::from_millis(100)).await;
    }
}

pub fn check_open_tab_login(
    marker: &Path,
    cancel: &CancellationToken,
    continue_login: &mut bool,
) -> Result<bool, AutoError> {
    let Some((port, path)) = debug_endpoint(marker)? else {
        return Ok(false);
    };
    tokio::runtime::Handle::current().block_on(interrupt(Duration::from_secs(2), cancel, async {
        if *continue_login && Cdp::continue_sign_in(port, &path).await? {
            *continue_login = false;
            return Ok(false);
        }
        Ok(Cdp::calendar_has_login(port, &path, PAGE_STATE).await?)
    }))
}

pub fn finish_sign_in(
    auth: &mut AuthenticationService,
    cancel: &CancellationToken,
    seconds: u64,
) -> Result<bool, AutoError> {
    let marker = auth.start_automation(true)?;
    let result = tokio::runtime::Handle::current().block_on(async {
        let deadline = Duration::from_secs(seconds);
        let mut browser = interrupt(deadline, cancel, connect(&marker)).await?;
        let result = interrupt(deadline, cancel, async {
            Ok(browser.finish_sign_in(PAGE_STATE).await?)
        })
        .await;
        let _ = timeout(Duration::from_secs(2), browser.close()).await;
        result
    });
    auth.close().map_err(BrowserError::from)?;
    result
}

fn debug_endpoint(marker: &Path) -> Result<Option<(u16, String)>, AutoError> {
    let text = match std::fs::read_to_string(marker) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(BrowserError::System(error).into()),
    };
    let mut lines = text.lines();
    if let (Some(port), Some(path)) = (lines.next(), lines.next())
        && let Ok(port) = port.parse::<u16>()
        && port != 0
        && let Some(suffix) = path.strip_prefix("/devtools/browser/")
        && !suffix.is_empty()
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Ok(Some((port, path.to_owned())));
    }
    Ok(None)
}
async fn interrupt<T>(
    duration: Duration,
    cancel: &CancellationToken,
    operation: impl Future<Output = Result<T, AutoError>>,
) -> Result<T, AutoError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(AutoError::Cancelled),
        result = timeout(duration, operation) => result.map_err(|_| AutoError::Timeout)?,
    }
}

async fn transaction(
    browser: &mut Cdp,
    calendar: &mut CalendarService,
    day: NaiveDate,
    duration: Duration,
    cancel: &CancellationToken,
) -> Result<AutoResult, AutoError> {
    let Some(progress) = interrupt(duration, cancel, load_progress(browser, day, false)).await?
    else {
        return Ok(AutoResult::SignInRequired);
    };
    if let Some(reward) = calendar.automatic_attempt(day) {
        return Ok(verified(progress, reward));
    }
    if progress.marked() {
        return Ok(AutoResult::Observed(ManualOutcome::AlreadyClaimed));
    }
    let products = interrupt(duration, cancel, async {
        Ok(browser.response(Endpoint::Products).await?)
    })
    .await?;
    let Some(reward) = available_reward(day, progress, &products)? else {
        return Ok(AutoResult::Observed(ManualOutcome::Unavailable));
    };
    interrupt(duration, cancel, async {
        while !eligible_cell(browser, reward, false).await? {
            sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    })
    .await?;
    if cancel.is_cancelled() {
        return Err(AutoError::Cancelled);
    }
    let now = Utc::now();
    if game_day(now) != day || until_next_game_day(now) < Duration::from_secs(5) {
        return Err(AutoError::DifferentDay);
    }
    // Reserve the one write for this game day before asking the browser to click.
    if !calendar.reserve_automatic_attempt(day, reward)? {
        return Ok(AutoResult::PendingVerification);
    }
    let dispatched = interrupt(duration, cancel, eligible_cell(browser, reward, true)).await;
    match dispatched {
        Ok(false) => {
            calendar.discard_unstarted_attempt()?;
            return Err(AutoError::Unexpected);
        }
        Ok(true) => {
            if let Err(error) = interrupt(duration, cancel, async {
                let response = browser.response(Endpoint::Purchase).await?;
                if response["status"].as_str() == Some("ok") {
                    Ok(())
                } else {
                    Err(AutoError::Unexpected)
                }
            })
            .await
            {
                if matches!(error, AutoError::Site(CdpError::RateLimited(_))) {
                    return Err(error);
                }
                tracing::warn!(%error, "ответ на отметку требует перепроверки");
            }
        }
        Err(AutoError::Cancelled) => return Err(AutoError::Cancelled),
        Err(error) => tracing::warn!(%error, "результат нажатия требует перепроверки"),
    }
    let Some(after) = interrupt(duration, cancel, load_progress(browser, day, true)).await? else {
        return Ok(AutoResult::SignInRequired);
    };
    Ok(verified(after, reward))
}

#[derive(Clone, Copy)]
struct Progress {
    count: u8,
    daily_claim: bool,
    daily_complete: bool,
}

impl Progress {
    fn marked(self) -> bool {
        self.daily_claim || self.daily_complete
    }
}

async fn load_progress(
    browser: &mut Cdp,
    day: NaiveDate,
    reload: bool,
) -> Result<Option<Progress>, AutoError> {
    browser.load_calendar(reload).await?;
    let server = browser.response(Endpoint::Time).await?;
    let seconds = server.as_i64().ok_or(AutoError::Unexpected)?;
    let time = DateTime::from_timestamp(seconds, 0).ok_or(AutoError::Unexpected)?;
    if game_day(time) != day {
        return Err(AutoError::DifferentDay);
    }
    if !browser
        .eval(PAGE_STATE)
        .await?
        .as_bool()
        .ok_or(AutoError::Unexpected)?
    {
        return Ok(None);
    }
    let response = browser.response(Endpoint::Inventory).await?;
    parse_progress(day, &response).map(Some)
}

fn parse_progress(day: NaiveDate, response: &Value) -> Result<Progress, AutoError> {
    let counter = format!("{}ru_counter_claim", month_code(day));
    let mut progress = Progress {
        count: 0,
        daily_claim: false,
        daily_complete: false,
    };
    for entitlement in response["data"].as_array().ok_or(AutoError::Unexpected)? {
        let code = entitlement["code"].as_str().ok_or(AutoError::Unexpected)?;
        if code != counter && code != "daily_claim" && code != "daily_complete" {
            continue;
        }
        let amount = entitlement["amount"]
            .as_u64()
            .or_else(|| entitlement["amount"].as_str()?.parse().ok())
            .ok_or(AutoError::Unexpected)?;
        match code {
            "daily_claim" => progress.daily_claim = amount > 0,
            "daily_complete" => progress.daily_complete = amount > 0,
            _ => {
                progress.count = u8::try_from(amount)
                    .ok()
                    .filter(|count| *count <= 31)
                    .ok_or(AutoError::Unexpected)?
            }
        }
    }
    Ok(progress)
}

fn month_code(day: NaiveDate) -> String {
    day.format("%b%y").to_string().to_ascii_lowercase()
}

fn available_reward(
    day: NaiveDate,
    progress: Progress,
    products: &Value,
) -> Result<Option<u8>, AutoError> {
    let items = products["data"]["items"]
        .as_array()
        .ok_or(AutoError::Unexpected)?;
    let next = progress.count + 1;
    let code = format!("claim_{}_{next}", month_code(day));
    Ok((!progress.marked()
        && next <= 31
        && items
            .iter()
            .any(|item| item["product_code"].as_str() == Some(&code)))
    .then_some(next))
}

fn verified(progress: Progress, reward: u8) -> AutoResult {
    if progress.count >= reward || (progress.daily_claim && progress.count + 1 == reward) {
        AutoResult::Observed(ManualOutcome::Claimed)
    } else {
        AutoResult::PendingVerification
    }
}

async fn eligible_cell(browser: &mut Cdp, reward: u8, click: bool) -> Result<bool, AutoError> {
    let expression = format!(
        r#"
        (() => {{
            if (!({PAGE_STATE})) return false;
            const cells = [...document.querySelectorAll('#root [class]')]
              .filter(el => [...el.classList].some(name => name.startsWith('CalendarItem_base__')));
            const cell = cells[{reward} - 1];
            if (!(cell instanceof HTMLElement) ||
                ![...cell.classList].some(name => name.startsWith('CalendarItem_default__')) ||
                [...cell.classList].some(name => name.startsWith('CalendarItem_complete__'))) return false;
            if ({click}) cell.click();
            return true;
        }})()
    "#
    );
    browser
        .eval(&expression)
        .await?
        .as_bool()
        .ok_or(AutoError::Unexpected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    fn fresh_profile(directory: &tempfile::TempDir) -> AuthenticationService {
        for name in ["edge", "chrome"] {
            let profile = directory.path().join(name);
            std::fs::create_dir_all(&profile).unwrap();
            let state = profile.join("Local State");
            if !state.exists() {
                std::fs::write(state, "{}").unwrap();
            }
        }
        AuthenticationService::new(directory.path().to_owned())
    }

    #[tokio::test]
    #[ignore = "требуется локальная установка Edge или Chrome"]
    async fn reusing_the_profile_restores_a_saved_browser_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut issued = false;
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                // Chromium can open speculative connections and close them without a request.
                let Ok(Ok(header)) = timeout(Duration::from_secs(2), async {
                    let mut header = Vec::new();
                    while !header.ends_with(b"\r\n\r\n") {
                        header.push(client.read_u8().await?);
                    }
                    Ok::<_, std::io::Error>(header)
                })
                .await
                else {
                    continue;
                };
                let header = String::from_utf8(header).unwrap();
                let (body, extra) = if !issued && header.starts_with("GET /sign-in ") {
                    issued = true;
                    ("saved", "Set-Cookie: fixture_session=signed_in; Path=/\r\n")
                } else if header.starts_with("GET /calendar ")
                    || header.starts_with("GET /other-profile ")
                {
                    let signed_in = header.lines().any(|line| {
                        line.to_ascii_lowercase().starts_with("cookie:")
                            && line.contains("fixture_session=signed_in")
                    });
                    (if signed_in { "signed in" } else { "guest" }, "")
                } else {
                    ("", "")
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{extra}\r\n{body}",
                    body.len()
                );
                client.write_all(response.as_bytes()).await.unwrap();
                client.shutdown().await.unwrap();
                if header.starts_with("GET /calendar ") {
                    break;
                }
            }
        });

        let directory = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        for (profile, page, expected) in [
            (&directory, "sign-in", "saved"),
            (&other, "other-profile", "guest"),
            (&directory, "calendar", "signed in"),
        ] {
            // Instantiate a fresh service each time, as after restarting the assistant.
            let mut auth = fresh_profile(profile);
            let marker = auth.start_automation(true).unwrap();
            let mut browser = timeout(Duration::from_secs(30), connect(&marker))
                .await
                .unwrap()
                .unwrap();
            let page_url = json!(format!("{url}/{page}"));
            // A manual check must leave the existing browser and its original tab alive.
            let temporary = timeout(Duration::from_secs(10), connect(&marker))
                .await
                .unwrap()
                .unwrap();
            temporary.close_tab().await;
            browser
                .eval(&format!(
                    "setTimeout(() => location.assign({page_url}), 0); true"
                ))
                .await
                .unwrap();
            let body = timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(value) = browser
                        .eval("document.body?.textContent?.trim() ?? ''")
                        .await
                        && let Some(text @ ("saved" | "signed in" | "guest")) = value.as_str()
                    {
                        break text.to_owned();
                    }
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap();
            timeout(Duration::from_secs(5), browser.close())
                .await
                .unwrap();
            auth.close().unwrap();
            assert_eq!(body, expected);
        }
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "требуется доступ к публичному табелю и установленный браузер"]
    async fn reads_public_calendar_without_an_account() {
        let directory = tempfile::tempdir().unwrap();
        let mut auth = fresh_profile(&directory);
        let marker = auth.start_automation(true).unwrap();
        let mut browser = timeout(Duration::from_secs(30), connect(&marker))
            .await
            .unwrap()
            .unwrap();
        let status = timeout(
            Duration::from_secs(30),
            load_progress(&mut browser, game_day(Utc::now()), false),
        )
        .await;
        let (port, path) = debug_endpoint(&marker).unwrap().unwrap();
        let visible_login = timeout(
            Duration::from_secs(5),
            Cdp::calendar_has_login(port, &path, PAGE_STATE),
        )
        .await;
        timeout(Duration::from_secs(5), browser.close())
            .await
            .unwrap();
        auth.close().unwrap();
        assert!(status.unwrap().unwrap().is_none());
        assert!(!visible_login.unwrap().unwrap());
    }

    #[tokio::test]
    #[ignore = "требуется локальная установка Edge или Chrome"]
    async fn restarts_browser_when_only_the_background_processes_remain() {
        let directory = tempfile::tempdir().unwrap();
        let mut auth = fresh_profile(&directory);
        let marker = auth.start_automation(true).unwrap();
        let mut browser = timeout(Duration::from_secs(30), connect(&marker))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(browser.eval("location.href").await.unwrap(), "about:blank");
        let earlier_endpoint = std::fs::read_to_string(&marker).unwrap();
        // Leave the browser process running, as Edge can do after its last window closes.
        drop(browser);
        let marker = auth.start_automation(true).unwrap();
        let mut browser = timeout(Duration::from_secs(30), connect(&marker))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(std::fs::read_to_string(&marker).unwrap(), earlier_endpoint);
        assert_eq!(browser.eval("location.href").await.unwrap(), "about:blank");
        timeout(Duration::from_secs(5), browser.close())
            .await
            .unwrap();
        auth.close().unwrap();
    }

    async fn mocked_browser(
        day: NaiveDate,
        already_marked: bool,
        persist_click: bool,
        recovery: Option<bool>,
    ) -> (Cdp, tokio::task::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let mut clicks = 0;
            let mut navigations = 0;
            let mut inventory_requests = 0;
            let mut sign_ins = 0;
            let mut marked = already_marked;
            while let Some(Ok(frame)) = socket.next().await {
                let Message::Text(frame) = frame else {
                    continue;
                };
                let command: Value = serde_json::from_str(frame.as_str()).unwrap();
                let method = command["method"].as_str().unwrap();
                let id = &command["id"];
                let mut requests = Vec::new();
                let result = match method {
                    "Target.createTarget" => json!({"targetId":"calendar"}),
                    "Target.attachToTarget" => json!({"sessionId":"test-page"}),
                    "Page.navigate"
                        if command["params"]["url"] == crate::config::CALENDAR_LOGIN_URL =>
                    {
                        sign_ins += 1;
                        json!({})
                    }
                    "Page.navigate" if command["params"]["url"] == crate::config::CALENDAR_URL => {
                        navigations += 1;
                        requests.extend([
                            ("clock", "https://tanki.su/timestamp/"),
                            (
                                "inventory",
                                "https://tanki.su/mtup/claim_product/get_inventory_entitlements/",
                            ),
                            (
                                "products",
                                "https://tanki.su/mtup/claim_product/get_products_list/",
                            ),
                        ]);
                        json!({"loaderId": format!("calendar-{navigations}")})
                    }
                    "Runtime.evaluate" => {
                        if command["params"]["expression"]
                            .as_str()
                            .unwrap()
                            .contains("if (true) cell.click()")
                        {
                            clicks += 1;
                            marked |= persist_click;
                            requests.push((
                                "purchase",
                                "https://tanki.su/mtup/claim_product/purchase_product_vc/",
                            ));
                        }
                        let signed_in = match recovery {
                            Some(ok) => sign_ins == 1 && ok,
                            None => true,
                        };
                        json!({"result":{"value":signed_in}})
                    }
                    "Network.getResponseBody" => {
                        let requested = command["params"]["requestId"].as_str().unwrap();
                        let data = match requested {
                            "clock" => {
                                json!(day.and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp())
                            }
                            "inventory" => {
                                inventory_requests += 1;
                                json!({"data":[{"code":"daily_claim", "amount": u8::from(marked)}]})
                            }
                            "products" => {
                                json!({"data":{"items":[{"product_code": format!("claim_{}_1", month_code(day))}]}})
                            }
                            "purchase" => json!({"status":"ok"}),
                            unexpected => panic!("unexpected request: {unexpected}"),
                        };
                        let body = data.to_string();
                        if requested == "clock" {
                            json!({"body":STANDARD.encode(body),"base64Encoded":true})
                        } else {
                            json!({"body":body,"base64Encoded":false})
                        }
                    }
                    _ => json!({}),
                };
                socket
                    .send(Message::Text(
                        json!({"id":id,"result":result}).to_string().into(),
                    ))
                    .await
                    .unwrap();
                for (request, url) in requests {
                    for event in [
                        json!({"sessionId":"test-page","method":"Network.responseReceived","params":{
                            "requestId":request,"loaderId":format!("calendar-{navigations}"),"response":{"url":url,"status":200}
                        }}),
                        json!({"sessionId":"test-page","method":"Network.loadingFinished","params":{"requestId":request}}),
                    ] {
                        socket
                            .send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                    }
                }
                if method == "Browser.close" {
                    assert_eq!(sign_ins, usize::from(recovery.is_some()));
                    assert_eq!(
                        inventory_requests,
                        if recovery == Some(false) {
                            0
                        } else if clicks == 0 {
                            1
                        } else {
                            2
                        }
                    );
                    return clicks;
                }
            }
            panic!("test browser disconnected before Browser.close");
        });
        (
            Cdp::connect(port, "/devtools/browser/test").await.unwrap(),
            server,
        )
    }

    #[tokio::test]
    async fn detects_login_in_the_existing_tab_without_creating_a_tab_or_marking_the_calendar() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for signed_in in [false, true] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                for (method, result) in [
                    (
                        "Target.getTargets",
                        json!({
                            "targetInfos":[
                                {"targetId":"auth-redirect","type":"page","url":"https://lesta.ru/id/"},
                                {"targetId":"unrelated","type":"page","url":"https://example.test/"},
                                {"targetId":"calendar","type":"page","url":crate::config::CALENDAR_URL}
                            ]
                        }),
                    ),
                    (
                        "Target.attachToTarget",
                        json!({"sessionId":"calendar-session"}),
                    ),
                    ("Runtime.evaluate", json!({"result":{"value":signed_in}})),
                ] {
                    let frame = socket.next().await.unwrap().unwrap();
                    let command: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(command["method"], method);
                    match method {
                        "Target.attachToTarget" => {
                            assert_eq!(command["params"]["targetId"], "calendar")
                        }
                        "Runtime.evaluate" => {
                            assert_eq!(command["sessionId"], "calendar-session");
                            assert_eq!(command["params"]["expression"], PAGE_STATE);
                        }
                        _ => {}
                    }
                    socket
                        .send(Message::Text(
                            json!({"id":command["id"],"result":result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }
            }
        });
        for expected in [false, true] {
            let confirmed = timeout(
                Duration::from_secs(3),
                Cdp::calendar_has_login(port, "/devtools/browser/test", PAGE_STATE),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(confirmed, expected);
        }
        server.await.unwrap();
    }

    #[test]
    fn confirming_login_preserves_and_restores_the_existing_reward_status() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        let (mut calendar, _) = CalendarService::load(path.clone()).unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
        calendar
            .observe_site(day, Some(ManualOutcome::AlreadyClaimed))
            .unwrap();
        calendar.observe_site(day, None).unwrap();
        assert!(calendar.confirm_site_login().unwrap());
        assert!(!calendar.confirm_site_login().unwrap());
        let (restored, _) = CalendarService::load(path).unwrap();
        assert_eq!(
            restored.auth_status(),
            crate::calendar::AuthenticationStatus::ConfirmedBySite
        );
        assert_eq!(
            restored.status(day),
            crate::calendar::CalendarStatus::AlreadyClaimed
        );
    }

    #[tokio::test]
    async fn ignores_an_existing_mark_and_only_reports_persisted_success() {
        let day = game_day(Utc::now());
        for (old_mark, confirms, expected, clicks) in [
            (
                true,
                false,
                AutoResult::Observed(ManualOutcome::AlreadyClaimed),
                0,
            ),
            (false, true, AutoResult::Observed(ManualOutcome::Claimed), 1),
            (false, false, AutoResult::PendingVerification, 1),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("state.json");
            let (mut calendar, _) = CalendarService::load(path.clone()).unwrap();
            let (mut browser, server) = mocked_browser(day, old_mark, confirms, None).await;
            let result = transaction(
                &mut browser,
                &mut calendar,
                day,
                Duration::from_secs(3),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(result, expected);
            browser.close().await;
            assert_eq!(server.await.unwrap(), clicks);
            if expected == AutoResult::PendingVerification {
                let (mut restored, _) = CalendarService::load(path).unwrap();
                let (mut browser, server) = mocked_browser(day, false, false, None).await;
                let result = transaction(
                    &mut browser,
                    &mut restored,
                    day,
                    Duration::from_secs(3),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
                assert_eq!(result, AutoResult::PendingVerification);
                browser.close().await;
                assert_eq!(server.await.unwrap(), 0);
            }
        }
    }

    #[tokio::test]
    async fn tries_site_sign_in_once_and_only_continues_if_confirmed() {
        let day = game_day(Utc::now());
        for restored in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let (mut calendar, _) =
                CalendarService::load(folder.path().join("state.json")).unwrap();
            let (mut browser, server) = mocked_browser(day, true, false, Some(restored)).await;
            let result = check_with_recovery(
                &mut browser,
                &mut calendar,
                day,
                Duration::from_secs(3),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(
                result,
                if restored {
                    AutoResult::Observed(ManualOutcome::AlreadyClaimed)
                } else {
                    AutoResult::SignInRequired
                }
            );
            browser.close().await;
            assert_eq!(server.await.unwrap(), 0);
        }
    }

    #[test]
    fn server_flags_and_product_list_prevent_a_duplicate_or_wrong_reward() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
        let products = json!({"data":{"items":[{"product_code":"claim_dec26_7"}]}});
        let previous = parse_progress(
            day,
            &json!({"data":[{"code":"dec26ru_counter_claim","amount":"6"}]}),
        )
        .unwrap();
        assert_eq!(available_reward(day, previous, &products).unwrap(), Some(7));
        assert_eq!(verified(previous, 7), AutoResult::PendingVerification);
        let claimed = Progress {
            daily_claim: true,
            ..previous
        };
        assert_eq!(available_reward(day, claimed, &products).unwrap(), None);
        assert_eq!(
            verified(claimed, 7),
            AutoResult::Observed(ManualOutcome::Claimed)
        );
        let completed = Progress {
            count: 7,
            daily_complete: true,
            ..previous
        };
        assert_eq!(
            verified(completed, 7),
            AutoResult::Observed(ManualOutcome::Claimed)
        );
        assert_eq!(
            available_reward(
                day,
                previous,
                &json!({"data":{"items":[{"product_code":"claim_nov26_7"}]}})
            )
            .unwrap(),
            None
        );
    }
}
