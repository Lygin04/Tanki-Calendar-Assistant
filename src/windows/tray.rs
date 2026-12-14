use super::{
    APP_TITLE, autostart_service::AutoStartStatus, message,
    notification_service::NotificationService, owned, wide,
};
use crate::calendar::{AuthenticationStatus, CalendarStatus};
use anyhow::Result;
use chrono::NaiveDate;
use std::{
    io,
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{Arc, mpsc},
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};
use windows_sys::Win32::{
    Foundation::{WAIT_FAILED, WAIT_OBJECT_0},
    System::Threading::{CreateEventW, INFINITE, SetEvent},
    UI::WindowsAndMessaging::{
        DispatchMessageW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO, MSG, MWMO_INPUTAVAILABLE,
        MessageBoxW, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
        TranslateMessage, WM_QUIT,
    },
};

pub enum Action {
    Select(usize),
    AddAccount,
    CheckAll,
    OpenCalendar(usize),
    CheckCalendar(usize),
    MarkManually(usize, NaiveDate),
    ForgetSession(usize),
    ToggleMonitoring,
    ToggleAutomatic,
    ToggleNotifications,
    ToggleAutostart,
    OpenSettings,
    ReloadSettings,
    OpenLogs,
    Exit,
}

#[derive(Clone)]
pub struct Snapshot {
    pub selected: usize,
    pub accounts: Vec<String>,
    pub can_check_all: bool,
    pub day: NaiveDate,
    pub calendar: CalendarStatus,
    pub authentication: AuthenticationStatus,
    pub can_record: bool,
    pub monitoring_enabled: bool,
    pub automatic: bool,
    pub checking: bool,
    pub notifications_enabled: bool,
    pub autostart: AutoStartStatus,
}

pub enum Update {
    Snapshot(Snapshot),
    Notice(String),
    Info(&'static str),
    Error(String),
    Stopped,
}

#[derive(Clone)]
pub struct UiSender {
    wake: Arc<OwnedHandle>,
    updates: mpsc::Sender<Update>,
}

impl UiSender {
    pub fn send(&self, update: Update) {
        if self.updates.send(update).is_ok() {
            // The Arc keeps this Win32 event alive on both sides of the channel.
            unsafe {
                SetEvent(self.wake.as_raw_handle());
            }
        }
    }
}

pub struct Tray {
    notification: NotificationService,
    icon: TrayIcon,
    menu: StatusItems,
    model: Snapshot,
    updates: mpsc::Receiver<Update>,
    wake: Arc<OwnedHandle>,
    actions: tokio::sync::mpsc::Sender<Action>,
}

struct StatusItems {
    root: Menu,
    accounts: Submenu,
    all: MenuItem,
    reward: MenuItem,
    check: MenuItem,
    website: MenuItem,
    record: MenuItem,
    pause: CheckMenuItem,
    automatic: CheckMenuItem,
    autostart: CheckMenuItem,
    notifications: CheckMenuItem,
}

impl StatusItems {
    fn new() -> Result<Self> {
        let reward = MenuItem::new("", false, None);
        let check = item("check", "Проверить и отметить табель");
        let website = item("open-calendar", "Открыть табель на сайте");
        let record = item("record", "Я отметил табель на сайте");
        let pause = CheckMenuItem::with_id("pause", "Пауза фоновых проверок", true, false, None);
        let automatic =
            CheckMenuItem::with_id("automatic", "Отмечать автоматически", true, false, None);
        let autostart =
            CheckMenuItem::with_id("autostart", "Запускать вместе с Windows", true, false, None);
        let notifications =
            CheckMenuItem::with_id("notifications", "Уведомления Windows", true, true, None);
        let settings = Submenu::with_items(
            "Настройки",
            true,
            &[
                &automatic,
                &pause,
                &notifications,
                &autostart,
                &PredefinedMenuItem::separator(),
                &item("settings", "Изменить файл настроек"),
                &item("reload", "Применить изменения"),
                &item("logs", "Открыть папку журналов"),
                &PredefinedMenuItem::separator(),
                &item("logout", "Удалить сохранённый вход"),
            ],
        )?;
        let accounts = Submenu::new("Аккаунты", true);
        let all = item("all", "Проверить и отметить все аккаунты");
        let root = Menu::with_items(&[
            &reward,
            &PredefinedMenuItem::separator(),
            &website,
            &PredefinedMenuItem::separator(),
            &accounts,
            &settings,
            &item("exit", "Закрыть помощник"),
        ])?;
        Ok(Self {
            root,
            accounts,
            all,
            reward,
            check,
            website,
            record,
            pause,
            automatic,
            autostart,
            notifications,
        })
    }

    fn render(&self, state: &Snapshot) -> Result<()> {
        self.accounts
            .set_text(format!("Аккаунты · выбран №{}", state.selected + 1));
        let current = self.accounts.items();
        if current.len() != state.accounts.len() + 2
            || current
                .iter()
                .take(state.accounts.len())
                .zip(&state.accounts)
                .any(|(entry, title)| entry.as_menuitem().is_none_or(|item| item.text() != *title))
        {
            for index in (0..current.len()).rev() {
                self.accounts.remove_at(index);
            }
            for (index, title) in state.accounts.iter().enumerate() {
                self.accounts
                    .append(&item(&format!("account-{index}"), title))?;
            }
            self.accounts.append(&PredefinedMenuItem::separator())?;
            self.accounts
                .append(&item("add-account", "Добавить аккаунт"))?;
        }
        self.reward.set_text(if state.checking {
            "Проверяю табель…"
        } else {
            reward_status(state.calendar, state.authentication)
        });
        self.website.set_text(match state.authentication {
            AuthenticationStatus::Required | AuthenticationStatus::Unknown => {
                "Войти в аккаунт Lesta"
            }
            AuthenticationStatus::ConfirmedByUser | AuthenticationStatus::ConfirmedBySite => {
                "Открыть табель на сайте"
            }
        });
        let show_check = state.automatic && state.authentication.is_signed_in();
        self.set_visible(&self.check, 2, show_check)?;
        self.check.set_enabled(!state.checking);
        let marked = matches!(
            state.calendar,
            CalendarStatus::Claimed | CalendarStatus::AlreadyClaimed
        );
        self.set_visible(
            &self.record,
            3 + usize::from(show_check),
            state.can_record && state.authentication.is_signed_in() && !marked,
        )?;
        let position = 3
            + usize::from(show_check)
            + usize::from(state.can_record && state.authentication.is_signed_in() && !marked);
        self.set_visible(
            &self.all,
            position,
            state.automatic && state.accounts.len() > 1 && state.can_check_all,
        )?;
        self.all.set_enabled(!state.checking);
        self.pause.set_checked(!state.monitoring_enabled);
        self.automatic.set_checked(state.automatic);
        self.autostart
            .set_checked(state.autostart == AutoStartStatus::Enabled);
        self.autostart.set_text(match state.autostart {
            AutoStartStatus::DifferentExecutable => "Исправить путь автозапуска",
            AutoStartStatus::Unknown => "Автозапуск: не удалось проверить",
            _ => "Запускать вместе с Windows",
        });
        self.notifications.set_checked(state.notifications_enabled);
        Ok(())
    }

    fn set_visible(&self, item: &MenuItem, position: usize, visible: bool) -> Result<()> {
        let present = self
            .root
            .items()
            .iter()
            .any(|entry| entry.id() == item.id());
        match (present, visible) {
            (false, true) => self.root.insert(item, position)?,
            (true, false) => self.root.remove(item)?,
            _ => {}
        }
        Ok(())
    }
}

impl Tray {
    pub fn new(
        actions: tokio::sync::mpsc::Sender<Action>,
        model: Snapshot,
    ) -> Result<(Self, UiSender)> {
        let menu = StatusItems::new()?;
        menu.render(&model)?;
        let icon = TrayIconBuilder::new()
            .with_tooltip(format!("{APP_TITLE} {}", env!("CARGO_PKG_VERSION")))
            .with_icon(calendar_icon(tint(&model))?)
            .with_menu(Box::new(menu.root.clone()))
            .with_menu_on_left_click(true)
            .build()?;
        let notification = NotificationService::new(icon.window_handle());
        let wake = Arc::new(owned(unsafe { CreateEventW(null(), 0, 0, null()) })?);
        let (tx, updates) = mpsc::channel();
        let tray = Self {
            notification,
            icon,
            updates,
            wake: Arc::clone(&wake),
            actions,
            model,
            menu,
        };
        Ok((tray, UiSender { wake, updates: tx }))
    }

    pub fn run(mut self) -> Result<()> {
        let wake = self.wake.as_raw_handle();
        loop {
            // Wait for either Tokio updates or Windows messages without polling the tray.
            let ready = unsafe {
                MsgWaitForMultipleObjectsEx(1, &wake, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
            };
            if ready == WAIT_FAILED {
                return Err(io::Error::last_os_error().into());
            }
            if ready == WAIT_OBJECT_0 {
                while let Ok(update) = self.updates.try_recv() {
                    match update {
                        Update::Snapshot(model) => self.update(model),
                        Update::Notice(text) => self.notification.show(&text),
                        Update::Info(text) => message(text, false),
                        Update::Error(text) => message(&text, true),
                        Update::Stopped => return Ok(()),
                    }
                }
            }
            let mut msg = MSG::default();
            // Dispatch on the thread that owns the tray HWND and native menu.
            while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                for event in MenuEvent::receiver().try_iter() {
                    if let Some(action) = self.action(event.id().0.as_str()) {
                        if matches!(action, Action::Exit) {
                            return Ok(());
                        }
                        if let Err(error) = self.actions.try_send(action) {
                            tracing::warn!(%error, "не удалось передать действие из трея");
                            self.render();
                        }
                    }
                }
            }
        }
    }

    fn action(&self, id: &str) -> Option<Action> {
        let action = match id {
            "check" => Action::CheckCalendar(self.model.selected),
            "all" => Action::CheckAll,
            "add-account" => Action::AddAccount,
            id if id.starts_with("account-") => {
                Action::Select(id.strip_prefix("account-")?.parse().ok()?)
            }
            "open-calendar" => Action::OpenCalendar(self.model.selected),
            "record" => Action::MarkManually(self.model.selected, self.model.day),
            "automatic" => Action::ToggleAutomatic,
            "logout" if self.confirm_logout() => Action::ForgetSession(self.model.selected),
            "pause" => Action::ToggleMonitoring,
            "autostart" => Action::ToggleAutostart,
            "notifications" => Action::ToggleNotifications,
            "settings" => Action::OpenSettings,
            "reload" => Action::ReloadSettings,
            "logs" => Action::OpenLogs,
            "exit" => Action::Exit,
            _ => return None,
        };
        Some(action)
    }

    fn confirm_logout(&self) -> bool {
        let prompt = wide(format!(
            "Удалить вход и отметки аккаунта №{}? Остальные аккаунты сохранятся.",
            self.model.selected + 1
        ));
        let title = wide(APP_TITLE);
        unsafe {
            MessageBoxW(
                self.icon.window_handle(),
                prompt.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            ) == IDYES
        }
    }

    fn update(&mut self, model: Snapshot) {
        if model.day != self.model.day {
            self.notification.new_day();
        }
        if tint(&model) != tint(&self.model)
            && let Err(error) =
                calendar_icon(tint(&model)).and_then(|icon| Ok(self.icon.set_icon(Some(icon))?))
        {
            tracing::warn!(%error, "обновление иконки трея");
        }
        self.model = model;
        self.render();
    }

    fn render(&self) {
        if let Err(error) = self.menu.render(&self.model) {
            tracing::warn!(%error, "обновление меню трея");
        }
    }
}

fn item(id: &str, text: &str) -> MenuItem {
    MenuItem::with_id(id, text, true, None)
}

fn reward_status(status: CalendarStatus, authentication: AuthenticationStatus) -> &'static str {
    match status {
        CalendarStatus::Unknown if authentication == AuthenticationStatus::ConfirmedBySite => {
            "Вход выполнен · табель ещё не проверен"
        }
        CalendarStatus::Unknown => "Сегодня: табель ещё не проверен",
        CalendarStatus::Available => "Сегодня: табель можно отметить",
        CalendarStatus::AlreadyClaimed | CalendarStatus::Claimed => "Сегодня: табель отмечен",
        CalendarStatus::Unavailable => "Сегодня: отметка недоступна",
        CalendarStatus::AuthenticationRequired => "Для проверки требуется вход",
        CalendarStatus::NetworkError => "Ошибка сети",
        CalendarStatus::ServiceError => "Не удалось проверить табель",
    }
}

fn tint(model: &Snapshot) -> [u8; 3] {
    if !model.monitoring_enabled {
        return [148, 163, 184];
    }
    match model.calendar {
        CalendarStatus::Claimed | CalendarStatus::AlreadyClaimed => [74, 222, 128],
        CalendarStatus::Available | CalendarStatus::Unavailable => [250, 204, 21],
        CalendarStatus::AuthenticationRequired
        | CalendarStatus::NetworkError
        | CalendarStatus::ServiceError => [248, 113, 113],
        CalendarStatus::Unknown => [148, 163, 184],
    }
}

fn calendar_icon(color: [u8; 3]) -> Result<Icon> {
    let mut pixels = include_bytes!("../../assets/calendar.rgba").to_vec();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        if pixel[..3] == [148, 163, 184] {
            pixel[..3].copy_from_slice(&color);
        }
    }
    Ok(Icon::from_rgba(pixels, 32, 32)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions(menu: &StatusItems) -> Vec<String> {
        menu.root
            .items()
            .iter()
            .filter_map(|item| match item.id().0.as_str() {
                id @ ("check" | "open-calendar" | "record" | "exit") => Some(id.to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tray_shows_only_actions_relevant_to_the_current_state() {
        let menu = StatusItems::new().unwrap();
        let mut state = Snapshot {
            selected: 0,
            accounts: vec!["Аккаунт №1".into()],
            can_check_all: false,
            day: NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
            calendar: CalendarStatus::AuthenticationRequired,
            authentication: AuthenticationStatus::Required,
            can_record: false,
            monitoring_enabled: false,
            automatic: false,
            checking: false,
            notifications_enabled: true,
            autostart: AutoStartStatus::Disabled,
        };
        menu.render(&state).unwrap();
        assert_eq!(actions(&menu), ["open-calendar", "exit"]);
        assert_eq!(menu.website.text(), "Войти в аккаунт Lesta");
        assert!(menu.pause.is_checked());

        state.automatic = true;
        menu.render(&state).unwrap();
        assert_eq!(actions(&menu), ["open-calendar", "exit"]);
        state.can_record = true;
        state.authentication = AuthenticationStatus::ConfirmedBySite;
        state.calendar = CalendarStatus::Available;
        menu.render(&state).unwrap();
        assert_eq!(actions(&menu), ["check", "open-calendar", "record", "exit"]);
        assert_eq!(menu.website.text(), "Открыть табель на сайте");
        state.checking = true;
        menu.render(&state).unwrap();
        assert!(!menu.check.is_enabled());
        assert_eq!(menu.reward.text(), "Проверяю табель…");
        state.checking = false;
        menu.render(&state).unwrap();
        assert!(menu.check.is_enabled());

        state.accounts.push("Аккаунт №2 · нужен вход".into());
        state.can_check_all = true;
        menu.render(&state).unwrap();
        assert_eq!(menu.accounts.items().len(), 4);
        assert_eq!(menu.accounts.items()[1].id().0, "account-1");
        assert!(menu.root.items().iter().any(|entry| entry.id() == "all"));
        state.selected = 1;
        state.authentication = AuthenticationStatus::Required;
        menu.render(&state).unwrap();
        assert_eq!(menu.website.text(), "Войти в аккаунт Lesta");
        assert_eq!(actions(&menu), ["open-calendar", "exit"]);
        state.authentication = AuthenticationStatus::ConfirmedBySite;
        state.accounts[1] = "Аккаунт №2 · вход выполнен".into();

        state.automatic = false;
        menu.render(&state).unwrap();
        assert!(!menu.root.items().iter().any(|entry| entry.id() == "all"));
        assert_eq!(
            menu.accounts.items()[1].as_menuitem().unwrap().text(),
            state.accounts[1]
        );
        assert_eq!(actions(&menu), ["open-calendar", "record", "exit"]);

        state.calendar = CalendarStatus::AlreadyClaimed;
        menu.render(&state).unwrap();
        menu.render(&state).unwrap();
        assert_eq!(actions(&menu), ["open-calendar", "exit"]);
        assert_eq!(menu.reward.text(), "Сегодня: табель отмечен");

        state.authentication = AuthenticationStatus::Unknown;
        state.calendar = CalendarStatus::Unknown;
        state.can_record = false;
        menu.render(&state).unwrap();
        assert_eq!(actions(&menu), ["open-calendar", "exit"]);
        assert_eq!(menu.website.text(), "Войти в аккаунт Lesta");
    }
}
