use crate::config::{CALENDAR_LOGIN_URL, CALENDAR_URL};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, SystemTime},
};
use thiserror::Error;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("локальное соединение с браузером прервано")]
    Connection,
    #[error("неожиданный ответ браузера на этапе «{0}»")]
    Protocol(&'static str),
    #[error("браузер отклонил команду {method} (код {code})")]
    Command { method: &'static str, code: i64 },
    #[error("сайт вернул HTTP {0}")]
    Http(u16),
    #[error("сайт ограничил частоту проверок")]
    RateLimited(Option<Duration>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    Time,
    Inventory,
    Products,
    Purchase,
}

impl Endpoint {
    fn from_url(url: &str) -> Option<Self> {
        match url {
            "https://tanki.su/timestamp/" => Some(Self::Time),
            "https://tanki.su/mtup/claim_product/get_inventory_entitlements/" => {
                Some(Self::Inventory)
            }
            "https://tanki.su/mtup/claim_product/get_products_list/" => Some(Self::Products),
            "https://tanki.su/mtup/claim_product/purchase_product_vc/" => Some(Self::Purchase),
            _ => None,
        }
    }
}

struct Response {
    endpoint: Endpoint,
    request: String,
    status: u16,
    loader: String,
    retry_after: Option<Duration>,
}

pub struct Cdp {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    created_tab: Option<String>,
    session: String,
    loader: String,
    pending: HashMap<String, Response>,
    ready: VecDeque<Response>,
}

impl Cdp {
    pub async fn connect(port: u16, path: &str) -> Result<Self, CdpError> {
        let mut browser = Self::open_socket(port, path).await?;
        let target = browser
            .command("Target.createTarget", json!({"url":"about:blank"}), false)
            .await?;
        let target = target["targetId"]
            .as_str()
            .ok_or(CdpError::Protocol("открытие вкладки"))?;
        browser.created_tab = Some(target.to_owned());
        browser.attach(target).await?;
        browser.command("Network.enable", json!({}), true).await?;
        browser
            .command(
                "Network.setCacheDisabled",
                json!({"cacheDisabled":true}),
                true,
            )
            .await?;
        Ok(browser)
    }

    pub async fn calendar_has_login(
        port: u16,
        path: &str,
        expression: &str,
    ) -> Result<bool, CdpError> {
        let mut browser = Self::open_socket(port, path).await?;
        let result = browser
            .command("Target.getTargets", json!({}), false)
            .await?;
        let targets = result["targetInfos"]
            .as_array()
            .ok_or(CdpError::Protocol("список вкладок"))?;
        for target in targets {
            let Some(url) = target["url"].as_str() else {
                continue;
            };
            if target["type"] != "page" || !calendar_tab_url(url) {
                continue;
            }
            let id = target["targetId"]
                .as_str()
                .ok_or(CdpError::Protocol("вкладка календаря"))?;
            browser.attach(id).await?;
            if browser.eval(expression).await?.as_bool() == Some(true) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn continue_sign_in(port: u16, path: &str) -> Result<bool, CdpError> {
        let mut browser = Self::open_socket(port, path).await?;
        let result = browser
            .command("Target.getTargets", json!({}), false)
            .await?;
        let pages = result["targetInfos"]
            .as_array()
            .ok_or(CdpError::Protocol("список вкладок"))?
            .iter()
            .filter(|t| t["type"] == "page")
            .filter_map(|t| t["url"].as_str());
        if !returned_from_sign_in(pages) {
            return Ok(false);
        }
        browser
            .command(
                "Target.createTarget",
                json!({"url": CALENDAR_LOGIN_URL}),
                false,
            )
            .await?;
        Ok(true)
    }

    pub async fn finish_sign_in(&mut self, expression: &str) -> Result<bool, CdpError> {
        self.command("Page.navigate", json!({"url":"about:blank"}), true)
            .await?;
        self.command("Page.navigate", json!({"url":CALENDAR_LOGIN_URL}), true)
            .await?;
        let check = format!(
            "location.origin === 'https://lesta.ru' && location.pathname === '/id/signin/' && document.querySelector('input[type=password]') ? false : ({expression})"
        );
        loop {
            // Only a signed-in calendar can confirm that the cross-site sign-in succeeded.
            if let Ok(value) = self.eval(&check).await
                && let Some(signed_in) = value.as_bool()
            {
                return Ok(signed_in);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn open_socket(port: u16, path: &str) -> Result<Self, CdpError> {
        let (socket, _) = connect_async(format!("ws://127.0.0.1:{port}{path}"))
            .await
            .map_err(|_| CdpError::Connection)?;
        Ok(Self {
            socket,
            next_id: 0,
            created_tab: None,
            session: String::new(),
            loader: String::new(),
            pending: HashMap::new(),
            ready: VecDeque::new(),
        })
    }

    async fn attach(&mut self, target: &str) -> Result<(), CdpError> {
        let attached = self
            .command(
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
                false,
            )
            .await?;
        self.session = attached["sessionId"]
            .as_str()
            .ok_or(CdpError::Protocol("подключение к вкладке"))?
            .to_owned();
        Ok(())
    }

    pub async fn load_calendar(&mut self, reload: bool) -> Result<(), CdpError> {
        if reload {
            self.command("Page.navigate", json!({"url":"about:blank"}), true)
                .await?;
        }
        self.pending.clear();
        self.ready.clear();
        let result = self
            .command("Page.navigate", json!({"url":CALENDAR_URL}), true)
            .await?;
        if result.get("errorText").is_some() {
            return Err(CdpError::Connection);
        }
        self.loader = result["loaderId"]
            .as_str()
            .ok_or(CdpError::Protocol("загрузка страницы календаря"))?
            .to_owned();
        Ok(())
    }

    pub async fn eval(&mut self, expression: &str) -> Result<Value, CdpError> {
        let result = self
            .command(
                "Runtime.evaluate",
                json!({
                    "expression":expression, "returnByValue":true,
                }),
                true,
            )
            .await?;
        if result.get("exceptionDetails").is_some() {
            return Err(CdpError::Protocol("выполнение кода на странице"));
        }
        result["result"]
            .get("value")
            .cloned()
            .ok_or(CdpError::Protocol("чтение результата со страницы"))
    }

    pub async fn response(&mut self, endpoint: Endpoint) -> Result<Value, CdpError> {
        let response = loop {
            if let Some(position) = self
                .ready
                .iter()
                .position(|event| event.endpoint == endpoint && event.loader == self.loader)
            {
                break self
                    .ready
                    .remove(position)
                    .ok_or(CdpError::Protocol("получение ответа сайта"))?;
            }
            let event = self.receive().await?;
            self.track(&event);
        };
        if response.status == 429 {
            return Err(CdpError::RateLimited(response.retry_after));
        }
        if !(200..300).contains(&response.status) {
            return Err(CdpError::Http(response.status));
        }
        let body = self
            .command(
                "Network.getResponseBody",
                json!({"requestId":response.request}),
                true,
            )
            .await?;
        let payload = body["body"]
            .as_str()
            .ok_or(CdpError::Protocol("чтение ответа сайта"))?;
        // CDP returns binary response bodies as base64 even when the bytes contain JSON.
        let result = match body["base64Encoded"].as_bool() {
            Some(false) => serde_json::from_str(payload),
            Some(true) => {
                let bytes = STANDARD
                    .decode(payload)
                    .map_err(|_| CdpError::Protocol("кодировка ответа сайта"))?;
                serde_json::from_slice(&bytes)
            }
            None => return Err(CdpError::Protocol("кодировка ответа сайта")),
        };
        result.map_err(|_| CdpError::Protocol("разбор JSON сайта"))
    }

    pub async fn close_tab(mut self) {
        if let Some(target) = self.created_tab.take() {
            let _ = self
                .command("Target.closeTarget", json!({"targetId":target}), false)
                .await;
        }
    }

    pub async fn close(mut self) {
        let _ = self.command("Browser.close", json!({}), false).await;
    }

    async fn command(
        &mut self,
        method: &'static str,
        params: Value,
        page: bool,
    ) -> Result<Value, CdpError> {
        self.next_id += 1;
        let id = self.next_id;
        let mut message = json!({"id":id,"method":method,"params":params});
        if page {
            message["sessionId"] = json!(self.session);
        }
        self.socket
            .send(Message::Text(message.to_string().into()))
            .await
            .map_err(|_| CdpError::Connection)?;
        loop {
            let value = self.receive().await?;
            if value["id"].as_u64() == Some(id) {
                if let Some(code) = value["error"]["code"].as_i64() {
                    return Err(CdpError::Command { method, code });
                }
                return value
                    .get("result")
                    .cloned()
                    .ok_or(CdpError::Protocol(method));
            }
            self.track(&value);
        }
    }

    async fn receive(&mut self) -> Result<Value, CdpError> {
        while let Some(message) = self.socket.next().await {
            match message.map_err(|_| CdpError::Connection)? {
                Message::Text(text) => {
                    return serde_json::from_str(text.as_str())
                        .map_err(|_| CdpError::Protocol("обмен сообщениями с браузером"));
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        Err(CdpError::Connection)
    }

    fn track(&mut self, event: &Value) {
        if event["sessionId"].as_str() != Some(self.session.as_str()) {
            return;
        }
        let params = &event["params"];
        let Some(request) = params["requestId"].as_str() else {
            return;
        };
        match event["method"].as_str() {
            Some("Network.responseReceived") => {
                let info = &params["response"];
                if let Some(endpoint) = info["url"].as_str().and_then(Endpoint::from_url)
                    && let Some(status) = info["status"]
                        .as_u64()
                        .and_then(|code| u16::try_from(code).ok())
                {
                    let loader = params["loaderId"].as_str().unwrap_or_default().to_owned();
                    let retry_after = if status == 429 {
                        info["headers"]
                            .as_object()
                            .and_then(|headers| {
                                headers
                                    .iter()
                                    .find(|(name, _)| name.eq_ignore_ascii_case("Retry-After"))
                            })
                            .and_then(|(_, value)| value.as_str())
                            .and_then(|value| crate::http::retry_after(value, SystemTime::now()))
                    } else {
                        None
                    };
                    self.pending.insert(
                        request.to_owned(),
                        Response {
                            endpoint,
                            request: request.to_owned(),
                            status,
                            loader,
                            retry_after,
                        },
                    );
                }
            }
            Some("Network.loadingFinished") => {
                if let Some(response) = self.pending.remove(request) {
                    self.ready.push_back(response);
                }
            }
            Some("Network.loadingFailed") => {
                self.pending.remove(request);
            }
            _ => {}
        }
    }
}

fn calendar_tab_url(url: &str) -> bool {
    url.strip_prefix(CALENDAR_URL)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with(['?', '#']))
}

fn returned_from_sign_in<'a>(pages: impl Iterator<Item = &'a str>) -> bool {
    let mut landed = false;
    for url in pages {
        let path = url.split(['?', '#']).next().unwrap_or_default();
        if path.starts_with("https://lesta.ru/id/signin")
            || path.starts_with("https://tanki.su/auth/")
        {
            return false;
        }
        landed |= matches!(
            path,
            "https://lesta.ru/"
                | "https://lesta.ru/id/"
                | "https://lesta.ru/ru/"
                | "https://lesta.ru/personal/"
        ) || path.starts_with("https://lesta.ru/id/profile/");
    }
    landed
}

#[test]
fn sign_in_waits_for_the_lesta_landing_page() {
    assert!(!returned_from_sign_in(
        ["https://lesta.ru/id/", crate::config::SIGN_IN_URL].into_iter()
    ));
    assert!(!returned_from_sign_in(
        ["https://lesta.ru.example.org/id/"].into_iter()
    ));
    assert!(returned_from_sign_in(
        ["https://lesta.ru/id/?language=ru"].into_iter()
    ));
}
