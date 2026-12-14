use super::APP_TITLE;
use std::{collections::HashSet, mem::size_of};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::Shell::{
        NIF_INFO, NIF_STATE, NIIF_INFO, NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIS_HIDDEN, NOTIFYICONDATAW, Shell_NotifyIconW,
    },
};

const NOTIFICATION_ID: u32 = 60_000;

pub struct NotificationService {
    hwnd: HWND,
    shown: HashSet<String>,
}

impl NotificationService {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            shown: HashSet::new(),
        }
    }

    pub fn new_day(&mut self) {
        self.shown.clear();
    }

    pub fn show(&mut self, text: &str) {
        if self.shown.contains(text) {
            return;
        }
        let mut data = self.data();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME;
        for (out, unit) in data.szInfo.iter_mut().take(255).zip(text.encode_utf16()) {
            *out = unit;
        }
        for (out, unit) in data
            .szInfoTitle
            .iter_mut()
            .take(63)
            .zip(APP_TITLE.encode_utf16())
        {
            *out = unit;
        }
        // The hidden notification entry uses a separate ID attached to the live tray HWND.
        // If Explorer restarted, recreate the entry and try once again.
        unsafe {
            let mut shown = Shell_NotifyIconW(NIM_MODIFY, &data);
            if shown == 0 {
                let mut hidden = self.data();
                hidden.uFlags = NIF_STATE;
                hidden.dwState = NIS_HIDDEN;
                hidden.dwStateMask = NIS_HIDDEN;
                if Shell_NotifyIconW(NIM_ADD, &hidden) != 0 {
                    shown = Shell_NotifyIconW(NIM_MODIFY, &data);
                }
            }
            if shown != 0 {
                self.shown.insert(text.to_owned());
            } else {
                tracing::warn!("системная оболочка отклонила уведомление");
            }
        }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: NOTIFICATION_ID,
            ..Default::default()
        }
    }
}

impl Drop for NotificationService {
    fn drop(&mut self) {
        // During tray shutdown the HWND is still alive.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &self.data());
        }
    }
}
