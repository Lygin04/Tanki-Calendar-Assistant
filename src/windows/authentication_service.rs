use super::{autostart_service::registry_string, owned, wide};
use crate::{
    calendar::AuthenticationStatus,
    config::{CALENDAR_URL, SIGN_IN_URL},
};
use std::{
    env,
    ffi::OsString,
    fs, io,
    mem::size_of,
    os::windows::io::{AsRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;
use windows_sys::Win32::{
    Foundation::{HANDLE, HWND, LPARAM},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
            JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
        Threading::{
            CREATE_SUSPENDED, CreateProcessW, OpenProcess, PROCESS_INFORMATION,
            PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess,
        },
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    },
};

const WINDOW_STARTUP_GRACE: Duration = Duration::from_secs(3);

#[test]
fn interactive_destination_depends_on_sign_in() {
    for status in [
        AuthenticationStatus::Unknown,
        AuthenticationStatus::Required,
    ] {
        assert_eq!(
            Launch::Interactive(status).url(),
            "https://lesta.ru/id/signin/"
        );
    }
    for status in [
        AuthenticationStatus::ConfirmedBySite,
        AuthenticationStatus::ConfirmedByUser,
    ] {
        assert_eq!(Launch::Interactive(status).url(), CALENDAR_URL);
    }
}
const LOGIN_WINDOW_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
enum Launch {
    Interactive(AuthenticationStatus),
    Automation(bool),
}

impl Launch {
    fn url(self) -> &'static str {
        match self {
            Self::Interactive(status) if status.is_signed_in() => CALENDAR_URL,
            Self::Interactive(_) => SIGN_IN_URL,
            Self::Automation(_) => "about:blank",
        }
    }
}

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("установите Microsoft Edge или Google Chrome")]
    BrowserMissing,
    #[error("войдите в Lesta через меню приложения")]
    SignInRequired,
    #[error("закройте окно календаря, чтобы помощник мог запустить фоновую проверку")]
    ProfileInUse,
    #[error("операция с профилем браузера не выполнена")]
    System(#[from] io::Error),
}

pub struct AuthenticationService {
    profile: PathBuf,
    job: Option<OwnedHandle>,
    interactive_marker: Option<PathBuf>,
    saw_login_window: bool,
    last_launch: Option<Instant>,
}

impl AuthenticationService {
    pub fn new(profile: PathBuf) -> Self {
        Self {
            profile,
            job: None,
            interactive_marker: None,
            saw_login_window: false,
            last_launch: None,
        }
    }

    pub fn open(&mut self, status: AuthenticationStatus) -> Result<bool, BrowserError> {
        if self
            .last_launch
            .is_some_and(|time| time.elapsed() < Duration::from_secs(2))
        {
            return Ok(false);
        }
        let (exe, profile) = find_browser(&self.profile).ok_or(BrowserError::BrowserMissing)?;
        fs::create_dir_all(&profile)?;
        let marker = profile.join("DevToolsActivePort");
        if self.interactive_marker.as_deref() == Some(marker.as_path())
            && let Some(job) = &self.job
            && active_processes(job.as_raw_handle())? != 0
        {
            start(
                &exe,
                &profile,
                job.as_raw_handle(),
                Launch::Interactive(status),
            )?;
        } else {
            self.finish_previous_browser()?;
            clear_debug_marker(&marker)?;
            let job = create_browser_job()?;
            start(
                &exe,
                &profile,
                job.as_raw_handle(),
                Launch::Interactive(status),
            )?;
            self.job = Some(job);
            self.interactive_marker = Some(marker);
        }
        self.last_launch = Some(Instant::now());
        Ok(true)
    }

    pub fn interactive_marker(&mut self) -> io::Result<Option<&Path>> {
        let (Some(job), Some(marker)) = (&self.job, self.interactive_marker.as_deref()) else {
            return Ok(None);
        };
        let handle = job.as_raw_handle();
        if active_processes(handle)? == 0 {
            return Ok(None);
        }
        let visible = has_visible_window(handle)?;
        self.saw_login_window |= visible;
        // Wait for a cold browser to show up, but resume promptly after a seen window closes.
        let starting = !self.saw_login_window
            && self
                .last_launch
                .is_some_and(|started| started.elapsed() < LOGIN_WINDOW_STARTUP_TIMEOUT);
        Ok((visible || starting).then_some(marker))
    }

    pub fn start_automation(&mut self, headless: bool) -> Result<PathBuf, BrowserError> {
        self.finish_previous_browser()?;
        let (exe, profile) = find_browser(&self.profile).ok_or(BrowserError::BrowserMissing)?;
        if !profile.join("Local State").is_file() {
            return Err(BrowserError::SignInRequired);
        }
        let marker = profile.join("DevToolsActivePort");
        clear_debug_marker(&marker)?;
        let job = create_browser_job()?;
        start(
            &exe,
            &profile,
            job.as_raw_handle(),
            Launch::Automation(headless),
        )?;
        self.job = Some(job);
        Ok(marker)
    }

    fn finish_previous_browser(&mut self) -> Result<(), BrowserError> {
        let Some(job) = self.job.as_ref().map(AsRawHandle::as_raw_handle) else {
            return Ok(());
        };
        while active_processes(job)? != 0 {
            if has_visible_window(job)? {
                return Err(BrowserError::ProfileInUse);
            }
            // A just-started foreground browser may not have shown its first window yet.
            let remaining = self.last_launch.map_or(Duration::ZERO, |started| {
                WINDOW_STARTUP_GRACE.saturating_sub(started.elapsed())
            });
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(100)));
        }
        // Edge can keep our dedicated profile in use after the last window closes.
        // Reap only our job before reopening that profile for the background check.
        self.close()?;
        Ok(())
    }

    pub fn delete_session(&mut self) -> Result<(), BrowserError> {
        self.close()?;
        match fs::remove_dir_all(&self.profile) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn close(&mut self) -> io::Result<()> {
        self.last_launch = None;
        self.interactive_marker = None;
        self.saw_login_window = false;
        if let Some(job) = &self.job {
            let handle = job.as_raw_handle();
            if active_processes(handle)? != 0 {
                request_window_close(handle);
                for _ in 0..15 {
                    if active_processes(handle)? == 0 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                if active_processes(handle)? != 0 {
                    check(unsafe { TerminateJobObject(handle, 1) })?;
                    for _ in 0..15 {
                        if active_processes(handle)? == 0 {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    if active_processes(handle)? != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "браузер ещё завершает работу",
                        ));
                    }
                }
            }
            self.job = None;
        }
        Ok(())
    }
}

fn clear_debug_marker(marker: &Path) -> io::Result<()> {
    match fs::remove_file(marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn find_browser(profile_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut candidates = [
        (
            "edge",
            "msedge.exe",
            r"Microsoft\Edge\Application\msedge.exe",
        ),
        (
            "chrome",
            "chrome.exe",
            r"Google\Chrome\Application\chrome.exe",
        ),
    ];
    // An empty directory can be left by a failed launch. Prefer an initialized profile.
    if profile_root.join("chrome/Local State").is_file()
        && !profile_root.join("edge/Local State").is_file()
    {
        candidates.swap(0, 1);
    }
    candidates
        .into_iter()
        .find_map(|(browser, name, relative)| {
            find_executable(name, relative).map(|exe| (exe, profile_root.join(browser)))
        })
}

fn find_executable(name: &str, relative: &str) -> Option<PathBuf> {
    let key = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{name}");
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Ok(Some(value)) = registry_string(root, &key, "") {
            let path = PathBuf::from(value);
            if path.is_absolute() && path.is_file() {
                return Some(path);
            }
        }
    }
    ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|base| PathBuf::from(base).join(relative))
        .find(|path| path.is_absolute() && path.is_file())
}

fn create_browser_job() -> io::Result<OwnedHandle> {
    // The unnamed job and both process handles are private to this instance.
    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    Ok(job)
}

fn start(exe: &Path, profile: &Path, job: HANDLE, launch: Launch) -> io::Result<()> {
    let mut command = OsString::from("\"");
    command.push(exe);
    command.push("\" --user-data-dir=\"");
    command.push(profile);
    command
        .push("\" --no-first-run --disable-background-mode --restore-last-session --new-window ");
    command.push("--remote-debugging-address=127.0.0.1 --remote-debugging-port=0 ");
    if matches!(launch, Launch::Automation(true)) {
        command.push("--headless=new ");
    }
    command.push(launch.url());
    let mut command = wide(command);
    let exe = wide(exe);
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // Assign the suspended process before it can create any descendants.
    unsafe {
        check(CreateProcessW(
            exe.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED,
            null(),
            null(),
            &startup,
            &mut process,
        ))?;
        let process_handle = owned(process.hProcess)?;
        let thread_handle = owned(process.hThread)?;
        if let Err(error) = check(AssignProcessToJobObject(
            job,
            process_handle.as_raw_handle(),
        )) {
            TerminateProcess(process_handle.as_raw_handle(), 1);
            return Err(error);
        }
        if ResumeThread(thread_handle.as_raw_handle()) == u32::MAX {
            let error = io::Error::last_os_error();
            TerminateProcess(process_handle.as_raw_handle(), 1);
            return Err(error);
        }
    }
    Ok(())
}

fn active_processes(job: HANDLE) -> io::Result<u32> {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    check(unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            null_mut(),
        )
    })?;
    Ok(info.ActiveProcesses)
}

#[repr(C)]
struct JobProcessIds {
    assigned: u32,
    count: u32,
    ids: [usize; 256],
}

fn job_process_ids(job: HANDLE) -> io::Result<JobProcessIds> {
    let mut list = JobProcessIds {
        assigned: 0,
        count: 0,
        ids: [0; 256],
    };
    // Query only the PIDs owned by this job so unrelated windows need no process handles.
    check(unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicProcessIdList,
            (&mut list as *mut JobProcessIds).cast(),
            size_of::<JobProcessIds>() as u32,
            null_mut(),
        )
    })?;
    Ok(list)
}

impl JobProcessIds {
    fn processes(&self) -> &[usize] {
        &self.ids[..(self.count as usize).min(self.ids.len())]
    }
}

fn has_visible_window(job: HANDLE) -> io::Result<bool> {
    let list = job_process_ids(job)?;
    let mut observation = (list.processes(), false);
    // EnumWindows calls synchronously. An obscured or minimized window is protected too.
    check(unsafe { EnumWindows(Some(find_visible_window), (&raw mut observation) as LPARAM) })?;
    Ok(observation.1)
}

unsafe extern "system" fn find_visible_window(hwnd: HWND, context: LPARAM) -> i32 {
    unsafe {
        let (pids, visible) = &mut *(context as *mut (&[usize], bool));
        if !*visible && IsWindowVisible(hwnd) != 0 {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            *visible = pids.contains(&(pid as usize));
        }
    }
    1
}

fn request_window_close(job: HANDLE) {
    if let Ok(list) = job_process_ids(job) {
        let context = (job, list.processes());
        unsafe {
            EnumWindows(Some(close_window_in_job), (&raw const context) as LPARAM);
        }
    }
}

unsafe extern "system" fn close_window_in_job(hwnd: HWND, context: LPARAM) -> i32 {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        // EnumWindows calls synchronously, while the borrowed PID list is alive.
        let (job, pids) = &*(context as *const (HANDLE, &[usize]));
        if pids.contains(&(pid as usize))
            && let Ok(process) = owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid))
        {
            let mut in_job = 0;
            if IsProcessInJob(process.as_raw_handle(), *job, &mut in_job) != 0 && in_job != 0 {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }
    1
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
