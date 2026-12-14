use crate::{
    auto_calendar::{self, AutoError, AutoResult},
    calendar::{
        AuthenticationStatus, CalendarService, CalendarStatus, ManualOutcome, Observation,
        game_day, until_next_game_day,
    },
    config::{ClaimMode, ConfigService, Settings},
    game_monitor::{GameEvent, GameMonitorService, MonitorConfig, Running},
    logging,
    windows::{
        self,
        authentication_service::{AuthenticationService, BrowserError},
        autostart_service::{AutoStartService, AutoStartStatus},
        process_snapshot,
        tray::{Action, Snapshot, Tray, UiSender, Update},
    },
};
use anyhow::{Context, Result};
use chrono::{NaiveDate, Utc};
use std::{
    env,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{Registry, filter::LevelFilter, reload::Handle};

const MARKED_NOTICE: &str = "Табель проставлен. Зайдите в игру до 03:00 МСК для доставки награды";

pub fn entry() -> std::process::ExitCode {
    match ConfigService::discover()
        .map_err(anyhow::Error::from)
        .and_then(run)
    {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            windows::message(
                &format!("Не удалось запустить или продолжить работу приложения.\n\n{error:#}"),
                true,
            );
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(paths: ConfigService) -> Result<()> {
    let Some(_instance) = windows::acquire_instance(&paths.browser_dir)? else {
        return Ok(());
    };
    let (settings, recovered_config) = paths.load()?;
    let (_log_guard, log_filter) = logging::init(&paths.logs_dir, &settings.log_level)?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "запуск приложения");
    let (accounts, recovered_state) = Account::load_all(&paths)?;
    let executable = env::current_exe()?;
    let autostart = autostart_status(&executable);
    let (monitor_tx, monitor_rx) = watch::channel(MonitorConfig::from(&settings));
    let controller = Controller {
        accounts,
        selected: 0,
        spacing: Spacing::default(),
        paths,
        settings,
        log_filter,
        executable,
        autostart,
        monitor_tx,
        running: None,
        day: game_day(Utc::now()),
    };
    let (actions_tx, actions_rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let (tray, sender) = Tray::new(actions_tx, controller.snapshot())?;
    let worker_cancel = cancel.clone();
    let worker = thread::Builder::new()
        .name("calendar-worker".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("создание фоновой среды")
                .and_then(|runtime| {
                    runtime.block_on(run_worker(
                        controller,
                        actions_rx,
                        monitor_rx,
                        worker_cancel,
                        &sender,
                        recovered_config || recovered_state,
                    ))
                });
            sender.send(Update::Stopped);
            result
        })?;
    let ui_result = tray.run();
    cancel.cancel();
    let worker_result = worker
        .join()
        .map_err(|_| anyhow::anyhow!("фоновый поток завершился аварийно"))?;
    tracing::info!("завершение приложения");
    ui_result.and(worker_result)
}

struct Controller {
    paths: ConfigService,
    settings: Settings,
    log_filter: Handle<LevelFilter, Registry>,
    executable: PathBuf,
    autostart: AutoStartStatus,
    accounts: Vec<Account>,
    selected: usize,
    spacing: Spacing,
    monitor_tx: watch::Sender<MonitorConfig>,
    running: Option<Running>,
    day: NaiveDate,
}

struct Account {
    authentication: AuthenticationService,
    calendar: CalendarService,
    calendar_error: bool,
    login_watch: Option<LoginWatch>,
    next_auto_check: Option<Instant>,
    request: Request,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Request {
    #[default]
    Background,
    Batch,
    Single,
}

impl Account {
    fn load(paths: &ConfigService, index: usize) -> Result<(Self, bool)> {
        let (state, profile) = if index == 0 {
            (paths.state_path.clone(), paths.browser_dir.clone())
        } else {
            let dir = paths
                .state_path
                .with_file_name("accounts")
                .join((index + 1).to_string());
            (dir.join("state.json"), dir.join("browser-profile"))
        };
        let (mut calendar, recovered) = CalendarService::load(state)?;
        if calendar.auth_status().is_signed_in() && !profile.try_exists()? {
            calendar.observe_site(game_day(Utc::now()), None)?;
        }
        Ok((
            Self {
                authentication: AuthenticationService::new(profile),
                calendar,
                calendar_error: false,
                login_watch: None,
                next_auto_check: None,
                request: Request::Background,
            },
            recovered,
        ))
    }

    fn load_all(paths: &ConfigService) -> Result<(Vec<Self>, bool)> {
        let (first, mut recovered) = Self::load(paths, 0)?;
        let mut accounts = vec![first];
        let root = paths.state_path.with_file_name("accounts");
        while root.join((accounts.len() + 1).to_string()).try_exists()? {
            let (account, repaired) = Self::load(paths, accounts.len())?;
            recovered |= repaired;
            accounts.push(account);
        }
        Ok((accounts, recovered))
    }

    fn status(&self, day: NaiveDate) -> CalendarStatus {
        if self.calendar_error {
            CalendarStatus::ServiceError
        } else {
            self.calendar.status(day)
        }
    }

    fn schedule(&mut self, day: NaiveDate, request: Request) {
        if self.calendar.auth_status().is_signed_in() && !self.calendar.confirmed(day) {
            self.next_auto_check = Some(Instant::now());
            if request != Request::Background {
                self.request = request;
            }
        }
    }

    fn title(&self, index: usize, day: NaiveDate) -> String {
        let label = if !self.calendar.auth_status().is_signed_in() {
            "нужен вход"
        } else if self.calendar.confirmed(day) {
            "отмечен"
        } else if self.calendar_error {
            "ошибка проверки"
        } else if self.next_auto_check.is_some() {
            "в очереди"
        } else {
            "вход выполнен"
        };
        format!("Аккаунт №{} · {label}", index + 1)
    }
}

#[derive(Default)]
struct Spacing {
    previous: Option<(usize, Instant)>,
    limited_until: Option<Instant>,
}

impl Spacing {
    fn earliest(&self, index: usize, mut time: Instant) -> Instant {
        if let Some((last, until)) = self.previous
            && index != last
        {
            time = time.max(until);
        }
        if let Some(limit) = self.limited_until {
            time = time.max(limit);
        }
        time
    }

    fn completed(&mut self, index: usize, now: Instant) {
        self.previous = Some((index, now + Duration::from_secs(fastrand::u64(10..=60))));
    }
}

enum Event {
    Queue,
    Start(bool),
    Process(Option<Running>),
    Date,
    LoginPoll,
    Action(Action),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginWatch {
    AwaitingLogin { continue_login: bool },
    SignedIn,
}

async fn run_worker(
    mut controller: Controller,
    mut actions: mpsc::Receiver<Action>,
    monitor_config: watch::Receiver<MonitorConfig>,
    cancel: CancellationToken,
    ui: &UiSender,
    recovered: bool,
) -> Result<()> {
    let (process_tx, mut process_rx) = mpsc::unbounded_channel();
    let monitor_cancel = cancel.clone();
    let monitor = tokio::spawn(GameMonitorService::run(
        monitor_config,
        monitor_cancel,
        process_snapshot::scan,
        move |running| {
            let _ = process_tx.send(running);
        },
    ));
    let mut event = Event::Start(recovered);
    let result = loop {
        let sender = ui.clone();
        let check_cancel = cancel.clone();
        let task = tokio::task::spawn_blocking(move || {
            controller.handle(event, &sender, &check_cancel);
            controller
        });
        controller = match task.await {
            Ok(controller) => controller,
            Err(error) => {
                cancel.cancel();
                let _ = monitor.await;
                return Err(error.into());
            }
        };
        // A bounded heartbeat also corrects the date after clock changes or system sleep.
        let next_day = until_next_game_day(Utc::now()).min(std::time::Duration::from_secs(60));
        let wake = controller
            .next_check()
            .map(|(_, due)| due.saturating_duration_since(Instant::now()));
        event = tokio::select! {
            biased;
            () = cancel.cancelled() => break Ok(()),
            result = process_rx.recv() => match result {
                Some(running) => Event::Process(running),
                None => break Err(anyhow::anyhow!("мониторинг процессов остановлен")),
            },
            action = actions.recv() => match action {
                Some(Action::Exit) | None => break Ok(()),
                Some(action) => Event::Action(action),
            },
            () = tokio::time::sleep(Duration::from_secs(2)), if controller.accounts.iter().any(|a|a.login_watch.is_some()) => Event::LoginPoll,
            () = tokio::time::sleep(wake.unwrap_or_default()), if wake.is_some()=> Event::Queue,
            () = tokio::time::sleep(next_day) => Event::Date,
        };
    };
    cancel.cancel();
    let browser = tokio::task::spawn_blocking(move || {
        controller
            .accounts
            .iter_mut()
            .try_for_each(|a| a.authentication.close())
    });
    let monitor = monitor.await;
    if let Err(error) = browser.await? {
        tracing::warn!(%error, "завершение браузера");
    }
    monitor??;
    result
}

impl Controller {
    fn snapshot(&self) -> Snapshot {
        let selected = &self.accounts[self.selected];
        Snapshot {
            selected: self.selected,
            accounts: self
                .accounts
                .iter()
                .enumerate()
                .map(|(i, a)| a.title(i, self.day))
                .collect(),
            can_check_all: self
                .accounts
                .iter()
                .any(|a| a.calendar.auth_status().is_signed_in()),
            day: self.day,
            calendar: selected.status(self.day),
            authentication: selected.calendar.auth_status(),
            can_record: selected.calendar.can_record(self.day),
            monitoring_enabled: self.settings.monitoring_enabled,
            automatic: self.settings.claim_mode == ClaimMode::Automatic,
            checking: false,
            notifications_enabled: self.settings.notifications_enabled,
            autostart: self.autostart,
        }
    }

    fn next_check(&self) -> Option<(usize, Instant)> {
        if self.settings.claim_mode != ClaimMode::Automatic {
            return None;
        }
        self.accounts
            .iter()
            .enumerate()
            .filter_map(|(index, a)| {
                if a.request == Request::Background
                    && (!self.settings.monitoring_enabled || a.login_watch.is_some())
                {
                    return None;
                }
                let due = a.next_auto_check?;
                Some((index, self.spacing.earliest(index, due)))
            })
            .min_by_key(|(_, time)| *time)
    }

    fn schedule_all(&mut self, request: Request) {
        for a in &mut self.accounts {
            a.schedule(self.day, request);
        }
    }

    fn notify(&self, ui: &UiSender, index: usize, notices: Vec<&'static str>) {
        if self.settings.notifications_enabled {
            for notice in notices {
                ui.send(Update::Notice(format!("Аккаунт №{} — {notice}", index + 1)));
            }
        }
    }

    fn run_due(&mut self, ui: &UiSender, cancel: &CancellationToken) {
        let Some((index, due)) = self.next_check() else {
            return;
        };
        if due > Instant::now() {
            return;
        }
        let request = std::mem::take(&mut self.accounts[index].request);
        let mut notices = Vec::new();
        ui.send(Update::Snapshot(Snapshot {
            checking: true,
            ..self.snapshot()
        }));
        let result = self.accounts[index].check_automatically(
            &mut notices,
            cancel,
            request != Request::Background,
            &self.settings,
            self.day,
            &mut self.spacing,
        );
        self.spacing.completed(index, Instant::now());
        ui.send(Update::Snapshot(self.snapshot()));
        match result {
            Ok(text) if request == Request::Single => ui.send(Update::Info(text)),
            Ok(text) if request == Request::Batch && notices.is_empty() => notices.push(text),
            Err(error) if request == Request::Single => ui.send(Update::Error(error.to_string())),
            Err(error) => {
                tracing::warn!(account=index+1,%error,"проверка автоотметки");
                if request == Request::Batch {
                    notices.push("Не удалось проверить табель. Проверьте статус в меню.");
                }
            }
            _ => {}
        }
        self.notify(ui, index, notices);
    }

    fn handle(&mut self, event: Event, ui: &UiSender, cancel: &CancellationToken) {
        let today = game_day(Utc::now());
        if today != self.day {
            self.day = today;
            for a in &mut self.accounts {
                a.calendar_error = false;
                a.request = Request::Background;
                a.next_auto_check = None;
            }
            self.schedule_all(Request::Background);
            self.prune_logs();
        }
        let mut notices = Vec::new();
        match event {
            Event::Start(recovered) => {
                self.prune_logs();
                if recovered && self.settings.notifications_enabled {
                    ui.send(Update::Notice(
                        "Восстановлены настройки или состояние по умолчанию".into(),
                    ));
                }
                if self.settings.check_at_start() {
                    if self.settings.claim_mode == ClaimMode::Automatic {
                        self.schedule_all(Request::Background);
                        for (index, account) in self.accounts.iter().enumerate() {
                            if account.calendar.auth_status() == AuthenticationStatus::Required {
                                self.notify(
                                    ui,
                                    index,
                                    vec!["Войдите в Lesta заново через меню «Аккаунты»."],
                                );
                            } else if self.accounts.len() == 1
                                && account.calendar.auth_status() == AuthenticationStatus::Unknown
                            {
                                notices.push("Войдите в Lesta через меню помощника");
                            }
                        }
                    } else {
                        self.remind(&mut notices);
                    }
                }
            }
            Event::Process(running) => {
                if self.settings.claim_mode == ClaimMode::ManualConfirmation
                    && let Some(running) = running.filter(|_| self.settings.monitoring_enabled)
                    && self.update_processes(running, &mut notices)
                {
                    self.remind(&mut notices);
                }
            }
            Event::Action(Action::CheckCalendar(index)) => {
                let account = &mut self.accounts[index];
                if !account.calendar.auth_status().is_signed_in() {
                    ui.send(Update::Info("Сначала войдите в аккаунт Lesta."));
                } else if account.calendar.confirmed(self.day) {
                    ui.send(Update::Info("Табель за сегодня уже отмечен."));
                } else {
                    account.schedule(self.day, Request::Single);
                    if self.spacing.earliest(index, Instant::now()) > Instant::now() {
                        ui.send(Update::Info("Проверка добавлена в очередь. Помощник выдержит паузу между аккаунтами."));
                    }
                }
            }
            Event::Action(Action::CheckAll) => {
                self.schedule_all(Request::Batch);
                if self.next_check().is_none() {
                    ui.send(Update::Info("Все вошедшие аккаунты уже отмечены."));
                }
            }
            Event::Action(action) => {
                if let Err(error) = self.action(action, &mut notices) {
                    tracing::warn!(%error,"действие не выполнено");
                    ui.send(Update::Error(error.to_string()));
                }
            }
            Event::Date => self.autostart = autostart_status(&self.executable),
            Event::Queue => {}
            Event::LoginPoll => {
                for (index, account) in self.accounts.iter_mut().enumerate() {
                    if account.login_watch.is_none() {
                        continue;
                    }
                    let mut login_notices = Vec::new();
                    if let Err(error) =
                        account.poll_login(&mut login_notices, cancel, &self.settings, self.day)
                    {
                        tracing::debug!(%error,"ожидание входа на сайте");
                    }
                    if self.settings.notifications_enabled {
                        for notice in login_notices {
                            ui.send(Update::Notice(format!("Аккаунт №{} — {notice}", index + 1)));
                        }
                    }
                }
            }
        }
        ui.send(Update::Snapshot(self.snapshot()));
        self.notify(ui, self.selected, notices);
        self.run_due(ui, cancel);
    }
    fn update_processes(&mut self, running: Running, notices: &mut Vec<&'static str>) -> bool {
        let edges = self.running.unwrap_or_default().transitions(running);
        self.running = Some(running);
        let mut should_check = false;
        for event in edges.into_iter().flatten() {
            tracing::info!(?event, "состояние игрового процесса изменилось");
            let check = match event {
                GameEvent::LauncherStarted => self.settings.check_on_launcher_start,
                GameEvent::GameStarted => {
                    notices.push("Обнаружен запуск игрового клиента");
                    self.settings.check_on_game_start
                }
                _ => false,
            };
            should_check |= check;
        }
        should_check
    }
}
impl Account {
    fn poll_login(
        &mut self,
        notices: &mut Vec<&'static str>,
        cancel: &CancellationToken,
        settings: &Settings,
        day: NaiveDate,
    ) -> Result<()> {
        let Some(marker) = self.authentication.interactive_marker()? else {
            if matches!(
                self.login_watch.take(),
                Some(LoginWatch::AwaitingLogin { .. })
            ) && !self.calendar.auth_status().is_signed_in()
            {
                match auto_calendar::finish_sign_in(
                    &mut self.authentication,
                    cancel,
                    settings.request_timeout_seconds,
                ) {
                    Ok(true) => {
                        self.calendar.confirm_site_login()?;
                        self.calendar_error = false;
                        notices.push("Вход в Lesta подтверждён");
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "не удалось подтвердить вход после закрытия окна")
                    }
                }
            }
            self.schedule(day, Request::Background);
            return Ok(());
        };
        if let Some(LoginWatch::AwaitingLogin { continue_login }) = &mut self.login_watch
            && auto_calendar::check_open_tab_login(marker, cancel, continue_login)?
        {
            self.calendar.opened(day);
            if self.calendar.confirm_site_login()? {
                self.calendar_error = false;
                notices.push("Вход в Lesta подтверждён");
                tracing::info!("подтверждён вход в открытом табеле");
            }
            self.login_watch = Some(LoginWatch::SignedIn);
        }
        Ok(())
    }

    fn check_automatically(
        &mut self,
        notices: &mut Vec<&'static str>,
        cancel: &CancellationToken,
        forced: bool,
        settings: &Settings,
        day: NaiveDate,
        spacing: &mut Spacing,
    ) -> Result<&'static str> {
        self.next_auto_check = None;
        if self.calendar.confirmed(day) {
            return Ok("Табель за сегодня уже отмечен.");
        }
        let result = auto_calendar::check(
            &mut self.authentication,
            &mut self.calendar,
            settings,
            day,
            cancel,
            forced,
        );
        self.next_auto_check = Some(Instant::now() + Duration::from_secs(300));
        self.calendar_error = false;
        let message = match result {
            Ok(AutoResult::Observed(outcome)) => {
                let changed = self.calendar.observe_site(day, Some(outcome))?;
                tracing::info!(?outcome, day = %day, "проверен результат автоотметки");
                if outcome == ManualOutcome::Claimed && changed && !forced {
                    notices.push(MARKED_NOTICE);
                }
                if self.calendar.confirmed(day) {
                    self.next_auto_check = None;
                }
                match outcome {
                    ManualOutcome::Claimed => MARKED_NOTICE,
                    ManualOutcome::AlreadyClaimed => "Табель за сегодня уже отмечен.",
                    ManualOutcome::Unavailable => "Сейчас нет доступной награды.",
                    ManualOutcome::Available => "Награда доступна. Откройте табель на сайте.",
                }
            }
            Ok(AutoResult::SignInRequired)
            | Err(AutoError::Browser(BrowserError::SignInRequired)) => {
                self.calendar.observe_site(day, None)?;
                self.next_auto_check = None;
                notices.push("Не удалось восстановить вход. Выберите этот аккаунт в меню и войдите в Lesta заново.");
                "Сайт просит войти заново. Выберите «Войти в аккаунт Lesta» в меню помощника."
            }
            Err(error @ AutoError::Browser(BrowserError::ProfileInUse)) => {
                self.next_auto_check = Some(Instant::now() + Duration::from_secs(60));
                if forced {
                    return Err(error.into());
                }
                "Окно табеля открыто."
            }
            Ok(AutoResult::PendingVerification) => {
                self.calendar_error = true;
                tracing::info!(day = %day, "отметка ожидает перепроверки");
                "Сайт пока не подтвердил отметку. Повторите проверку позже."
            }
            Err(AutoError::Cancelled) => "Проверка отменена.",
            Err(AutoError::DifferentDay) => "Игровой день сменился. Повторите проверку.",
            Err(error @ AutoError::Site(crate::windows::cdp::CdpError::RateLimited(delay))) => {
                self.calendar_error = true;
                let retry = delay
                    .unwrap_or(Duration::from_secs(300))
                    .clamp(Duration::from_secs(300), Duration::from_secs(31_536_000));
                spacing.limited_until = Instant::now().checked_add(retry);
                self.next_auto_check = spacing.limited_until;
                return Err(error.into());
            }
            Err(error) => {
                self.calendar_error = true;
                return Err(error.into());
            }
        };
        Ok(message)
    }
}
impl Controller {
    fn remind(&mut self, notices: &mut Vec<&'static str>) {
        if !self.settings.notifications_enabled {
            return;
        }
        match self.accounts[self.selected].calendar.remind(self.day) {
            Ok(false) => {}
            Ok(true) => {
                let notice = match self.accounts[self.selected].calendar.status(self.day) {
                    CalendarStatus::Available => {
                        "Награда доступна. Откройте календарь для получения"
                    }
                    CalendarStatus::AuthenticationRequired => {
                        "Войдите в аккаунт Леста через меню приложения"
                    }
                    _ if self.accounts[self.selected].calendar.auth_status()
                        == AuthenticationStatus::Unknown =>
                    {
                        "Откройте табель на сайте и войдите в Lesta"
                    }
                    _ => "Откройте табель, чтобы проверить сегодняшнюю награду",
                };
                tracing::info!(day = %self.day, "создано напоминание о проверке календаря");
                notices.push(notice);
            }
            Err(error) => tracing::warn!(%error, "сохранение напоминания"),
        }
    }

    fn action(&mut self, action: Action, notices: &mut Vec<&'static str>) -> Result<()> {
        match action {
            Action::Select(index) => {
                anyhow::ensure!(index < self.accounts.len(), "Аккаунт не найден");
                self.selected = index;
            }
            Action::AddAccount => {
                let index = self.accounts.len();
                let (account, _) = Account::load(&self.paths, index)?;
                self.accounts.push(account);
                self.selected = index;
                return self.action(Action::OpenCalendar(index), notices);
            }
            Action::CheckCalendar(_) | Action::CheckAll => unreachable!(),
            Action::OpenCalendar(index) => {
                let account = &mut self.accounts[index];
                match account.authentication.open(account.calendar.auth_status()) {
                    Ok(true) => {
                        account.calendar_error = false;
                        if account.calendar.auth_status().is_signed_in() {
                            account.calendar.opened(self.day);
                        }
                        account.login_watch = Some(LoginWatch::AwaitingLogin {
                            continue_login: !account.calendar.auth_status().is_signed_in(),
                        });
                        tracing::info!(day = %self.day, "открыто окно Lesta");
                    }
                    Ok(false) => {}
                    Err(error) => {
                        account.calendar_error = true;
                        if let BrowserError::System(ref cause) = error {
                            tracing::warn!(%cause, "запуск браузера календаря");
                        }
                        return Err(error.into());
                    }
                }
            }
            Action::MarkManually(index, day) => {
                let account = &mut self.accounts[index];
                anyhow::ensure!(
                    day == self.day,
                    "игровой день сменился. Откройте календарь ещё раз"
                );
                if account
                    .calendar
                    .observe(day, Observation::Reward(ManualOutcome::AlreadyClaimed))?
                {
                    tracing::info!(%day, "пользователь отметил табель на сайте");
                    notices.push(MARKED_NOTICE);
                }
                account.calendar_error = false;
                account.next_auto_check = None;
            }
            Action::ForgetSession(index) => {
                let account = &mut self.accounts[index];
                account.request = Request::Background;
                account.authentication.delete_session()?;
                account.calendar.forget_session()?;
                account.calendar_error = false;
                account.login_watch = None;
                account.next_auto_check = None;
                tracing::info!("локальная сессия удалена");
            }
            Action::ToggleMonitoring => {
                let mut next = self.paths.reload()?;
                next.monitoring_enabled = !self.settings.monitoring_enabled;
                self.save_settings(next)?;
            }
            Action::ToggleAutomatic => {
                let mut next = self.paths.reload()?;
                next.claim_mode = if self.settings.claim_mode == ClaimMode::Automatic {
                    ClaimMode::ManualConfirmation
                } else {
                    ClaimMode::Automatic
                };
                self.save_settings(next)?;
            }
            Action::ToggleNotifications => {
                let mut next = self.paths.reload()?;
                next.notifications_enabled = !self.settings.notifications_enabled;
                self.save_settings(next)?;
            }
            Action::ToggleAutostart => {
                let next_enabled =
                    AutoStartService::status(&self.executable)? != AutoStartStatus::Enabled;
                let previous = self.paths.reload()?;
                let mut next = previous.clone();
                next.autostart = next_enabled;
                self.paths.save(&next)?;
                if let Err(error) = AutoStartService::set(&self.executable, next_enabled) {
                    if let Err(restore_error) = self.paths.save(&previous) {
                        tracing::warn!(%restore_error, "восстановление настроек после ошибки автозагрузки");
                    }
                    return Err(error.into());
                }
                self.autostart = autostart_status(&self.executable);
                self.apply(next)?;
            }
            Action::ReloadSettings => {
                let next = self.paths.reload()?;
                self.update_autostart(next.autostart)?;
                self.apply(next)?;
                self.prune_logs();
            }
            Action::OpenSettings => {
                // Use the system editor even when .json has no registered file association.
                let system = env::var_os("SystemRoot")
                    .map(PathBuf::from)
                    .context("системный каталог Windows недоступен")?;
                std::process::Command::new(system.join("System32/notepad.exe"))
                    .arg(&self.paths.settings_path)
                    .spawn()
                    .context("не удалось открыть редактор настроек")?;
            }
            Action::OpenLogs => windows::shell_open(&self.paths.logs_dir)
                .context("не удалось открыть каталог журнала")?,
            Action::Exit => {}
        }
        Ok(())
    }

    fn save_settings(&mut self, next: Settings) -> Result<()> {
        self.paths.save(&next)?;
        self.apply(next)
    }

    fn update_autostart(&mut self, desired: bool) -> Result<()> {
        let current = AutoStartService::status(&self.executable)?;
        let target = if desired {
            AutoStartStatus::Enabled
        } else {
            AutoStartStatus::Disabled
        };
        if current == target {
            self.autostart = current;
            return Ok(());
        }
        AutoStartService::set(&self.executable, desired)?;
        self.autostart = AutoStartService::status(&self.executable)?;
        Ok(())
    }

    fn apply(&mut self, settings: Settings) -> Result<()> {
        if settings.claim_mode != self.settings.claim_mode
            || (settings.monitoring_enabled && !self.settings.monitoring_enabled)
        {
            for account in &mut self.accounts {
                account.next_auto_check = None;
                account.request = Request::Background;
            }
            if settings.claim_mode == ClaimMode::Automatic {
                self.schedule_all(Request::Background);
            }
        }
        self.log_filter
            .reload(settings.log_level.parse::<LevelFilter>()?)?;
        let monitor = MonitorConfig::from(&settings);
        self.monitor_tx.send_if_modified(|previous| {
            if *previous == monitor {
                false
            } else {
                *previous = monitor;
                true
            }
        });
        self.settings = settings;
        Ok(())
    }

    fn prune_logs(&self) {
        if let Err(error) = logging::prune(&self.paths.logs_dir, self.settings.log_retention_days) {
            tracing::warn!(%error, "удаление старых журналов");
        }
    }
}

fn autostart_status(executable: &std::path::Path) -> AutoStartStatus {
    AutoStartService::status(executable).unwrap_or_else(|error| {
        tracing::warn!(%error, "чтение автозагрузки");
        AutoStartStatus::Unknown
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc as std_mpsc, time::Duration};
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT},
    };

    #[test]
    fn account_state_and_daily_attempts_are_isolated_after_restart() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path();
        let paths = ConfigService {
            settings_path: base.join("config.json"),
            state_path: base.join("state.json"),
            browser_dir: base.join("browser-profile"),
            logs_dir: base.join("logs"),
        };
        let day = game_day(Utc::now());
        let (mut first, _) = Account::load(&paths, 0).unwrap();
        let (mut second, _) = Account::load(&paths, 1).unwrap();
        std::fs::create_dir_all(&paths.browser_dir).unwrap();
        std::fs::create_dir_all(base.join("accounts/2/browser-profile")).unwrap();
        first
            .calendar
            .observe_site(day, Some(ManualOutcome::AlreadyClaimed))
            .unwrap();
        second.calendar.confirm_site_login().unwrap();
        second.calendar.reserve_automatic_attempt(day, 2).unwrap();
        let (mut accounts, _) = Account::load_all(&paths).unwrap();
        assert_eq!(accounts.len(), 2);
        for a in &mut accounts {
            a.schedule(day, Request::Batch);
        }
        assert!(accounts[0].calendar.confirmed(day));
        assert_eq!(accounts[0].calendar.automatic_attempt(day), None);
        assert!(accounts[0].next_auto_check.is_none());
        assert_eq!(accounts[1].calendar.automatic_attempt(day), Some(2));
        assert!(accounts[1].next_auto_check.is_some());
        accounts[1].calendar.forget_session().unwrap();
        let (restored, _) = Account::load_all(&paths).unwrap();
        assert!(restored[0].calendar.auth_status().is_signed_in());
        assert!(!restored[1].calendar.auth_status().is_signed_in());
    }

    #[test]
    fn pauses_only_between_accounts_and_respects_server_limits() {
        let mut spacing = Spacing::default();
        let now = Instant::now();
        for _ in 0..100 {
            spacing.completed(0, now);
            assert_eq!(spacing.earliest(0, now), now);
            assert!((10..=60).contains(&(spacing.earliest(1, now) - now).as_secs()));
        }
        let limit = now + Duration::from_secs(300);
        spacing.limited_until = Some(limit);
        assert_eq!(spacing.earliest(1, now), limit);
    }

    #[test]
    #[ignore = "требуется интерактивная сессия Windows с Explorer"]
    fn desktop_smoke() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path();
        let paths = ConfigService {
            settings_path: base.join("config.json"),
            state_path: base.join("state.json"),
            browser_dir: base.join("browser-profile"),
            logs_dir: base.join("logs"),
        };
        let mut settings = Settings::default();
        settings.notifications_enabled = false;
        paths.save(&settings).unwrap();
        let owner = unsafe { GetCurrentThreadId() };
        let (stopped, wait) = std_mpsc::channel();
        let stop = thread::spawn(move || {
            let result = wait.recv_timeout(Duration::from_secs(20));
            drop(wait);
            if matches!(result, Err(std_mpsc::RecvTimeoutError::Timeout)) {
                assert_ne!(unsafe { PostThreadMessageW(owner, WM_QUIT, 0, 0) }, 0);
            }
        });
        let result = run(paths);
        let premature = stopped.send(()).is_ok();
        stop.join().unwrap();
        result.unwrap();
        assert!(!premature, "трей завершился до сообщения WM_QUIT");
        assert!(base.join("state.json").is_file());
        assert!(!base.join("browser-profile").exists());
    }
}
