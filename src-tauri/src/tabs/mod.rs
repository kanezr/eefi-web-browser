#[cfg(windows)]
use std::cell::RefCell;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tauri::{
    webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, WebviewBuilder},
    AppHandle, Emitter, Manager, State, Webview, WebviewUrl, WebviewWindowBuilder, Wry,
};
use url::Url;

use crate::adblock::{self, AdblockService};
use crate::nav::{parse_input, ParsedInput};
use crate::privacy::{self, PrivacyService};
use crate::storage::{
    get_setting, load_session, record_download_finish, record_download_start, record_history,
    set_setting, update_latest_title, DownloadLocation, DownloadProgress, DownloadPromptInfo,
    DownloadRuntime, SessionGroup, SessionSnapshot, SessionTab, StorageService,
};
use crate::tunnel::TunnelRuntime;

static PRIVATE_WINDOW_COUNTER: AtomicU64 = AtomicU64::new(1);
const TAB_SLEEP_SETTING_KEY: &str = "performance.tab_sleep_timeout_seconds";
const DEFAULT_TAB_SLEEP_TIMEOUT_SECONDS: u64 = 900;
const TAB_SLEEP_TIMEOUT_UNINITIALIZED: u64 = u64::MAX;
const TAB_SLEEP_SCAN_INTERVAL_SECONDS: u64 = 5;
const TAB_SLEEP_TIMEOUT_OPTIONS: &[u64] = &[0, 60, 300, 900, 1800, 3600];
const MAX_CLOSED_TABS: usize = 10;
const READER_MODE_SCRIPT: &str = include_str!("reader_mode.js");
#[cfg(windows)]
type DownloadOperation =
    webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2DownloadOperation;
#[cfg(windows)]
type DownloadStartingArgs =
    webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2DownloadStartingEventArgs;
#[cfg(windows)]
type DownloadDeferral = webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Deferral;

#[cfg(windows)]
thread_local! {
    static DOWNLOAD_OPERATIONS: RefCell<HashMap<String, DownloadOperation>> =
        RefCell::new(HashMap::new());
    static DOWNLOAD_SAVE_PROMPTS: RefCell<HashMap<String, (DownloadStartingArgs, DownloadDeferral)>> =
        RefCell::new(HashMap::new());
}

const TAB_GROUP_COLORS: &[&str] = &[
    "#4f7ff0", "#8d63d8", "#159b9a", "#2d9a65", "#d49a2b", "#e17a32", "#d75059", "#788397",
];

#[cfg(windows)]
fn retain_download_operation(id: String, operation: &DownloadOperation) {
    DOWNLOAD_OPERATIONS.with(|operations| {
        operations.borrow_mut().insert(id, operation.clone());
    });
}

#[cfg(windows)]
fn release_download_operation(id: &str) {
    DOWNLOAD_OPERATIONS.with(|operations| {
        operations.borrow_mut().remove(id);
    });
}

#[cfg(windows)]
fn retain_download_save_prompt(
    id: String,
    args: &DownloadStartingArgs,
    deferral: &DownloadDeferral,
) {
    DOWNLOAD_SAVE_PROMPTS.with(|prompts| {
        prompts
            .borrow_mut()
            .insert(id, (args.clone(), deferral.clone()));
    });
}

#[cfg(windows)]
fn take_download_save_prompt(id: &str) -> Option<(DownloadStartingArgs, DownloadDeferral)> {
    DOWNLOAD_SAVE_PROMPTS.with(|prompts| prompts.borrow_mut().remove(id))
}

#[cfg(windows)]
fn resolve_download_prompt_on_current_thread(
    runtime: &DownloadRuntime,
    id: &str,
    path: Option<String>,
) -> Result<(), String> {
    use windows::core::HSTRING;

    let Some((args, deferral)) = take_download_save_prompt(id) else {
        return Err("WebView2 download save prompt is no longer available.".to_string());
    };
    let prompt = match runtime.take_prompt(id) {
        Ok(prompt) => prompt,
        Err(error) => {
            if let Err(cancel_error) = unsafe { args.SetCancel(true) } {
                eprintln!(
                    "could not cancel download after its save request expired: {cancel_error}"
                );
            }
            if let Err(complete_error) = unsafe { deferral.Complete() } {
                eprintln!("could not complete expired download save request: {complete_error}");
            }
            return Err(error);
        }
    };

    let cancel_requested = path.is_none();
    let apply_result = if let Some(path) = path {
        let selected_path = HSTRING::from(path.as_str());
        (|| -> Result<(), String> {
            unsafe {
                args.SetResultFilePath(&selected_path)
                    .map_err(|error| format!("could not set download destination: {error}"))?;
            }
            runtime.select_prompt_destination(&prompt, path)
        })()
    } else {
        Ok(())
    };
    let cancel_requested = cancel_requested || apply_result.is_err();
    let cancel_result = if cancel_requested {
        match unsafe { args.SetCancel(true) } {
            Ok(()) => Ok(()),
            Err(error) => {
                eprintln!("could not cancel download after save prompt: {error}");
                Err(format!(
                    "could not cancel download after save prompt: {error}"
                ))
            }
        }
    } else {
        Ok(())
    };
    if cancel_requested {
        if let Err(error) = runtime.cancel_prompt(&prompt) {
            eprintln!("could not clear canceled download state: {error}");
        }
    }
    let complete_result = unsafe { deferral.Complete() }
        .map_err(|error| format!("could not complete download save prompt: {error}"));
    apply_result.and(cancel_result).and(complete_result)
}

pub async fn control_download_operation(
    app: &AppHandle,
    runtime: &DownloadRuntime,
    path: &str,
    action: &str,
) -> Result<bool, String> {
    #[cfg(windows)]
    {
        let Some((page_label, operation_id)) = runtime.control_target(path)? else {
            return Ok(false);
        };
        let page = app
            .get_webview(&page_label)
            .ok_or_else(|| "The download's browser tab is no longer available.".to_string())?;
        let cancel_requested = action == "cancel";
        if cancel_requested {
            runtime.set_cancel_requested(path, true)?;
        }
        let clear_cancel_marker = || {
            if cancel_requested {
                if let Err(error) = runtime.set_cancel_requested(path, false) {
                    eprintln!("could not clear canceled-download marker: {error}");
                }
            }
        };
        let action = action.to_string();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        if let Err(error) = page.with_webview(move |_| {
            let result = DOWNLOAD_OPERATIONS.with(|operations| {
                let operations = operations.borrow();
                let operation = operations
                    .get(&operation_id)
                    .ok_or_else(|| "Download is no longer active.".to_string())?;
                unsafe {
                    match action.as_str() {
                        "pause" => operation
                            .Pause()
                            .map_err(|error| format!("could not pause download: {error}")),
                        "resume" => operation
                            .Resume()
                            .map_err(|error| format!("could not resume download: {error}")),
                        "cancel" => operation
                            .Cancel()
                            .map_err(|error| format!("could not cancel download: {error}")),
                        _ => Err("unsupported download action".to_string()),
                    }
                }
            });
            if sender.send(result).is_err() {
                eprintln!("could not return download control result");
            }
        }) {
            clear_cancel_marker();
            return Err(format!("could not schedule download control: {error}"));
        }
        let result = match receiver.await {
            Ok(result) => result,
            Err(error) => {
                clear_cancel_marker();
                return Err(format!(
                    "could not receive download control result: {error}"
                ));
            }
        };
        if let Err(error) = result {
            clear_cancel_marker();
            return Err(error);
        }
        Ok(true)
    }

    #[cfg(not(windows))]
    {
        let _ = (app, runtime, path, action);
        Err("download controls are currently supported on Windows only".to_string())
    }
}

pub async fn resolve_download_prompt(
    app: &AppHandle,
    runtime: &DownloadRuntime,
    id: &str,
    path: Option<String>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let page_label = runtime.prompt_target(id)?;
        let page = app
            .get_webview(&page_label)
            .ok_or_else(|| "The download's browser tab is no longer available.".to_string())?;
        let runtime = runtime.clone();
        let id = id.to_string();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        page.with_webview(move |_| {
            let result = resolve_download_prompt_on_current_thread(&runtime, &id, path);
            if sender.send(result).is_err() {
                eprintln!("could not return download save prompt result");
            }
        })
        .map_err(|error| format!("could not schedule download save prompt: {error}"))?;
        receiver
            .await
            .map_err(|error| format!("could not receive download save prompt result: {error}"))?
    }

    #[cfg(not(windows))]
    {
        let _ = (app, runtime, id, path);
        Err("download save prompts are currently supported on Windows only".to_string())
    }
}

const DEVTOOLS_F12_SCRIPT: &str = r#"
document.addEventListener('keydown', event => {
  if ((event.ctrlKey || event.metaKey) && event.shiftKey && !event.altKey && event.key.toLowerCase() === 't' && !event.repeat) {
    event.preventDefault();
    const internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== 'function') {
      console.error('Eefi Browser: reopen-closed-tab shortcut is unavailable in this frame.');
      return;
    }
    internals.invoke('open_reopen_closed_tab')
      .catch(error => console.error('Eefi Browser: could not reopen the last closed tab.', error));
    return;
  }
  if ((event.ctrlKey || event.metaKey) && event.shiftKey && !event.altKey && event.key.toLowerCase() === 'k' && !event.repeat) {
    if (window.top !== window) return;
    event.preventDefault();
    const internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== 'function') {
      console.error('Eefi Browser: Oneko shortcut is unavailable in this frame.');
      return;
    }
    internals.invoke('oneko_toggle')
      .catch(error => console.error('Eefi Browser: could not toggle the Oneko cat.', error));
    return;
  }
  if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === 'f' && !event.repeat) {
    event.preventDefault();
    const internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== 'function') {
      console.error('Eefi Browser: find-in-page shortcut is unavailable in this frame.');
      return;
    }
    internals.invoke('open_find_bar')
      .catch(error => console.error('Eefi Browser: could not open find-in-page.', error));
    return;
  }
  if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === 'p' && !event.repeat) {
    event.preventDefault();
    const internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== 'function') {
      console.error('Eefi Browser: print shortcut is unavailable in this frame.');
      return;
    }
    internals.invoke('open_page_print_dialog')
      .catch(error => console.error('Eefi Browser: could not open print dialog.', error));
    return;
  }
  if (event.key !== 'F12' || event.repeat) return;
  event.preventDefault();
  const internals = window.__TAURI_INTERNALS__;
  if (!internals || typeof internals.invoke !== 'function') {
    console.error('Eefi Browser: DevTools shortcut is unavailable in this frame.');
    return;
  }
  internals.invoke('toggle_page_devtools')
    .catch(error => console.error('Eefi Browser: could not toggle DevTools.', error));
}, true);
"#;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub group_id: Option<String>,
    pub sleeping: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabStateSnapshot {
    pub tabs: Vec<TabInfo>,
    pub active_tab_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabGroup {
    pub id: String,
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FindResultEvent {
    tab_id: String,
    query: String,
    request_id: u64,
    match_count: i32,
    active_match_index: i32,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PageEvent {
    tab_id: String,
    url: String,
    title: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadSavePromptEvent {
    prompt_id: String,
    url: String,
    suggested_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TabSleepEvent {
    tab_id: String,
    sleeping: bool,
}

#[derive(Default)]
struct BrowserData {
    tabs: Vec<TabInfo>,
    closed_tabs: Vec<TabInfo>,
    inactive_since: HashMap<String, Instant>,
    active_downloads: HashSet<String>,
    groups: Vec<TabGroup>,
    active_tab_id: Option<String>,
    next_id: u64,
    next_group_id: u64,
    revision: u64,
    page_visible: bool,
    restore_attempted: bool,
    navigation_generations: HashMap<String, u64>,
}

#[derive(Clone)]
pub struct BrowserState(Arc<Mutex<BrowserData>>, Arc<BrowserContext>);

struct BrowserContext {
    window_label: String,
    is_private: bool,
    tab_lifecycle_lock: Mutex<()>,
    session_save_pending: AtomicBool,
    session_save_failed: AtomicBool,
    session_save_lock: tokio::sync::Mutex<()>,
}

impl Default for BrowserState {
    fn default() -> Self {
        Self::for_window("main".to_string(), false)
    }
}

impl BrowserState {
    fn for_window(window_label: String, is_private: bool) -> Self {
        Self(
            Arc::new(Mutex::new(BrowserData::default())),
            Arc::new(BrowserContext {
                window_label,
                is_private,
                tab_lifecycle_lock: Mutex::new(()),
                session_save_pending: AtomicBool::new(false),
                session_save_failed: AtomicBool::new(false),
                session_save_lock: tokio::sync::Mutex::new(()),
            }),
        )
    }

    fn page_label(&self, tab_id: &str) -> String {
        if self.1.window_label == "main" {
            format!("page-{tab_id}")
        } else {
            format!("page-{}-{tab_id}", self.1.window_label)
        }
    }

    fn window_label(&self) -> &str {
        &self.1.window_label
    }

    pub(super) fn is_private(&self) -> bool {
        self.1.is_private
    }

    pub(super) fn initialize(
        &self,
        initial_tab: TabInfo,
        groups: Vec<TabGroup>,
    ) -> Result<(), String> {
        let mut data = self
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        data.tabs.push(initial_tab);
        data.closed_tabs.clear();
        data.groups = groups;
        data.active_tab_id = Some("1".to_string());
        data.next_id = 2;
        data.next_group_id = data
            .groups
            .iter()
            .filter_map(|group| group.id.parse::<u64>().ok())
            .max()
            .unwrap_or_default()
            .saturating_add(1)
            .max(1);
        data.revision = 1;
        data.page_visible = true;
        Ok(())
    }

    fn persists_session(&self) -> bool {
        self.window_label() == "main"
    }
}

#[derive(Clone, Default)]
pub struct BrowserWindowStates(Arc<Mutex<HashMap<String, BrowserState>>>);

impl BrowserWindowStates {
    fn get(&self, label: &str) -> Result<BrowserState, String> {
        self.0
            .lock()
            .map_err(|_| "browser window state lock is poisoned".to_string())?
            .get(label)
            .cloned()
            .ok_or_else(|| "browser window is not initialized".to_string())
    }

    fn insert(&self, label: String, state: BrowserState) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "private window state lock is poisoned".to_string())?
            .insert(label, state);
        Ok(())
    }

    pub fn remove(&self, label: &str) {
        match self.0.lock() {
            Ok(mut states) => {
                states.remove(label);
            }
            Err(_) => eprintln!("browser window state lock poisoned during cleanup"),
        }
    }

    fn all(&self) -> Result<Vec<BrowserState>, String> {
        self.0
            .lock()
            .map_err(|_| "browser window state lock is poisoned".to_string())
            .map(|states| states.values().cloned().collect())
    }
}

#[derive(Clone)]
pub struct TabSleepPolicy(Arc<AtomicU64>);

impl Default for TabSleepPolicy {
    fn default() -> Self {
        Self(Arc::new(AtomicU64::new(TAB_SLEEP_TIMEOUT_UNINITIALIZED)))
    }
}

impl TabSleepPolicy {
    fn timeout_seconds(&self) -> u64 {
        match self.0.load(Ordering::Relaxed) {
            TAB_SLEEP_TIMEOUT_UNINITIALIZED => DEFAULT_TAB_SLEEP_TIMEOUT_SECONDS,
            seconds => seconds,
        }
    }

    fn set_timeout_seconds(&self, seconds: u64) {
        self.0.store(seconds, Ordering::Relaxed);
    }

    fn initialize_timeout_seconds(&self, seconds: u64) {
        let _ = self.0.compare_exchange(
            TAB_SLEEP_TIMEOUT_UNINITIALIZED,
            seconds,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

fn idle_tabs_past_timeout(data: &BrowserData, now: Instant, timeout: Duration) -> Vec<String> {
    data.tabs
        .iter()
        .filter(|tab| {
            data.active_tab_id.as_deref() != Some(&tab.id)
                && !tab.sleeping
                && !data.active_downloads.contains(&tab.id)
                && data
                    .inactive_since
                    .get(&tab.id)
                    .is_some_and(|inactive_since| now.duration_since(*inactive_since) >= timeout)
        })
        .map(|tab| tab.id.clone())
        .collect()
}

fn sleep_inactive_tabs(app: &AppHandle, state: &BrowserState, timeout: Duration) {
    let _lifecycle_guard = match state.1.tab_lifecycle_lock.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => return,
        Err(std::sync::TryLockError::Poisoned(_)) => {
            eprintln!("browser tab lifecycle lock poisoned while checking sleeping tabs");
            return;
        }
    };
    let now = Instant::now();
    let candidates = match state.0.lock() {
        Ok(data) => idle_tabs_past_timeout(&data, now, timeout),
        Err(_) => {
            eprintln!("browser tab state lock poisoned while checking sleeping tabs");
            return;
        }
    };

    for tab_id in candidates {
        let label = state.page_label(&tab_id);
        match app.get_webview(&label) {
            Some(view) => {
                if let Err(error) = view.close() {
                    if let Ok(mut data) = state.0.lock() {
                        data.inactive_since.insert(tab_id.clone(), Instant::now());
                    }
                    eprintln!("could not discard idle tab {tab_id}: {error}");
                    continue;
                }
            }
            None => eprintln!("idle tab {tab_id} had no page webview to discard"),
        }

        let sleeping = match state.0.lock() {
            Ok(mut data) => {
                if data.active_tab_id.as_deref() == Some(&tab_id) {
                    false
                } else if let Some(tab) = data.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                    tab.sleeping = true;
                    data.inactive_since.remove(&tab_id);
                    data.revision = data.revision.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            Err(_) => {
                eprintln!("browser tab state lock poisoned after discarding idle tab");
                false
            }
        };
        if sleeping {
            let event = TabSleepEvent {
                tab_id,
                sleeping: true,
            };
            if let Err(error) = app.emit_to(state.window_label(), "browser:tab-sleep", event) {
                eprintln!("could not notify browser chrome about a sleeping tab: {error}");
            }
        }
    }
}

fn validate_tab_sleep_timeout(seconds: u64) -> Result<(), String> {
    if TAB_SLEEP_TIMEOUT_OPTIONS.contains(&seconds) {
        Ok(())
    } else {
        Err("Choose a supported tab sleep timeout.".to_string())
    }
}

fn parse_tab_sleep_timeout(value: Option<String>) -> Result<u64, String> {
    let seconds = match value {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| "Saved tab sleep timeout is invalid.".to_string())?,
        None => DEFAULT_TAB_SLEEP_TIMEOUT_SECONDS,
    };
    validate_tab_sleep_timeout(seconds)?;
    Ok(seconds)
}

#[tauri::command]
pub async fn tab_sleep_timeout_get(
    storage: State<'_, StorageService>,
    policy: State<'_, TabSleepPolicy>,
) -> Result<u64, String> {
    let value = storage
        .with_connection(|connection| get_setting(connection, TAB_SLEEP_SETTING_KEY))
        .await?;
    let seconds = parse_tab_sleep_timeout(value)?;
    policy.set_timeout_seconds(seconds);
    Ok(seconds)
}

#[tauri::command]
pub async fn tab_sleep_timeout_set(
    seconds: u64,
    storage: State<'_, StorageService>,
    policy: State<'_, TabSleepPolicy>,
) -> Result<u64, String> {
    validate_tab_sleep_timeout(seconds)?;
    let value = seconds.to_string();
    storage
        .with_connection(move |connection| set_setting(connection, TAB_SLEEP_SETTING_KEY, &value))
        .await?;
    policy.set_timeout_seconds(seconds);
    Ok(seconds)
}

pub fn start_tab_sleep_monitor(
    app: AppHandle,
    normal_state: BrowserState,
    window_states: BrowserWindowStates,
    storage: StorageService,
    adblock: AdblockService,
    policy: TabSleepPolicy,
) {
    tauri::async_runtime::spawn(async move {
        match storage
            .with_connection(|connection| get_setting(connection, TAB_SLEEP_SETTING_KEY))
            .await
            .and_then(parse_tab_sleep_timeout)
        {
            Ok(seconds) => policy.initialize_timeout_seconds(seconds),
            Err(error) => eprintln!("could not load tab sleep preference: {error}"),
        }

        let mut interval =
            tokio::time::interval(Duration::from_secs(TAB_SLEEP_SCAN_INTERVAL_SECONDS));
        loop {
            interval.tick().await;
            let timeout_seconds = policy.timeout_seconds();
            let mut states = vec![normal_state.clone()];
            match window_states.all() {
                Ok(additional_states) => states.extend(additional_states),
                Err(error) => {
                    eprintln!("could not inspect browser windows for sleeping tabs: {error}");
                    continue;
                }
            }
            let mut active_hosts = HashSet::new();
            let mut state_pruning_succeeded = true;
            for state in &states {
                match prune_tab_runtime_maps(state) {
                    Ok(hosts) => active_hosts.extend(hosts),
                    Err(error) => {
                        eprintln!("could not prune browser tab runtime state: {error}");
                        state_pruning_succeeded = false;
                        break;
                    }
                }
            }
            if state_pruning_succeeded {
                if let Err(error) = adblock.prune_blocked_counts(&active_hosts) {
                    eprintln!("could not prune ad blocker counters: {error}");
                }
            }
            if timeout_seconds == 0 {
                continue;
            }
            let app_for_tick = app.clone();
            if let Err(error) = app.run_on_main_thread(move || {
                let timeout = Duration::from_secs(timeout_seconds);
                for state in states {
                    sleep_inactive_tabs(&app_for_tick, &state, timeout);
                }
            }) {
                eprintln!("could not schedule tab sleep check: {error}");
            }
        }
    });
}

fn prune_tab_runtime_maps(state: &BrowserState) -> Result<HashSet<String>, String> {
    let mut data = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?;
    let active_tab_ids = data
        .tabs
        .iter()
        .map(|tab| tab.id.clone())
        .collect::<HashSet<_>>();
    data.navigation_generations
        .retain(|tab_id, _| active_tab_ids.contains(tab_id));
    Ok(data
        .tabs
        .iter()
        .filter_map(|tab| Url::parse(&tab.url).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .filter_map(|url| url.host_str().map(str::to_ascii_lowercase))
        .collect())
}

fn state_for_window(
    label: &str,
    normal_state: &BrowserState,
    window_states: &BrowserWindowStates,
) -> Result<BrowserState, String> {
    if label == "main" {
        return Ok(normal_state.clone());
    }
    window_states.get(label)
}

fn is_page_webview_label(label: &str) -> bool {
    let Some(remainder) = label.strip_prefix("page-") else {
        return false;
    };
    let is_id = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    if is_id(remainder) {
        return true;
    }
    let Some((window_label, tab_id)) = remainder.rsplit_once('-') else {
        return false;
    };
    window_label
        .strip_prefix("private-")
        .or_else(|| window_label.strip_prefix("window-"))
        .is_some_and(is_id)
        && is_id(tab_id)
}

#[tauri::command]
pub fn browser_window_mode(webview: Webview<Wry>) -> bool {
    webview.window().label().starts_with("private-")
}

#[tauri::command]
pub async fn open_private_window(
    app: AppHandle,
    _webview: Webview<Wry>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<String, String> {
    ensure_private_webview_runtime()?;
    create_secondary_window(
        app,
        window_states.inner(),
        storage.inner().clone(),
        download_location.inner().clone(),
        adblock.inner().clone(),
        privacy.inner().clone(),
        true,
        TabInfo {
            id: "1".to_string(),
            title: "New tab".to_string(),
            url: "about:blank".to_string(),
            group_id: None,
            sleeping: false,
        },
        Vec::new(),
    )
}

#[tauri::command]
pub async fn open_browser_window(
    app: AppHandle,
    _webview: Webview<Wry>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<String, String> {
    create_secondary_window(
        app,
        window_states.inner(),
        storage.inner().clone(),
        download_location.inner().clone(),
        adblock.inner().clone(),
        privacy.inner().clone(),
        false,
        TabInfo {
            id: "1".to_string(),
            title: "New tab".to_string(),
            url: "about:blank".to_string(),
            group_id: None,
            sleeping: false,
        },
        Vec::new(),
    )
}

#[tauri::command]
pub async fn detach_tab_to_new_window(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock_service: State<'_, AdblockService>,
    privacy_service: State<'_, PrivacyService>,
) -> Result<TabStateSnapshot, String> {
    let source_state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    validate_tab_id(&tab_id)?;
    let (source_tab, group, source_is_last_tab) = {
        let data = source_state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let tab = data
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .cloned()
            .ok_or_else(|| "tab does not exist".to_string())?;
        let group = tab.group_id.as_ref().and_then(|group_id| {
            data.groups
                .iter()
                .find(|group| &group.id == group_id)
                .cloned()
        });
        (tab, group, data.tabs.len() == 1)
    };
    let target_url = safe_session_url(&source_tab.url)?;
    let target_group = group.map(|group| TabGroup {
        id: "1".to_string(),
        name: group.name,
        color: group.color,
    });
    let mut target_tab = source_tab.clone();
    target_tab.id = "1".to_string();
    target_tab.url = target_url.to_string();
    target_tab.group_id = target_group.as_ref().map(|group| group.id.clone());
    target_tab.sleeping = false;

    let target_label = create_secondary_window(
        app.clone(),
        window_states.inner(),
        storage.inner().clone(),
        download_location.inner().clone(),
        adblock_service.inner().clone(),
        privacy_service.inner().clone(),
        false,
        target_tab,
        target_group.into_iter().collect(),
    )?;

    if source_is_last_tab {
        let blank_url = Url::parse("about:blank")
            .map_err(|error| format!("could not construct blank page URL: {error}"))?;
        if let Err(error) = create_tab_internal(
            app.clone(),
            source_state.clone(),
            storage.inner().clone(),
            download_location.inner().clone(),
            adblock_service.inner().clone(),
            privacy_service.inner().clone(),
            blank_url,
            "New tab".to_string(),
            None,
        )
        .await
        {
            close_secondary_window(&app, window_states.inner(), &target_label);
            return Err(error);
        }
    }

    let snapshot = match close_tab_for_state(
        &app,
        &tab_id,
        &source_state,
        storage.inner(),
        download_location.inner(),
        adblock_service.inner(),
        privacy_service.inner(),
        false,
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            close_secondary_window(&app, window_states.inner(), &target_label);
            return Err(error);
        }
    };
    Ok(snapshot)
}

fn close_secondary_window(app: &AppHandle, window_states: &BrowserWindowStates, label: &str) {
    window_states.remove(label);
    if let Some(window) = app.get_window(label) {
        if let Err(error) = window.close() {
            eprintln!("could not close browser window after tab detach failed: {error}");
        }
    }
}

fn create_secondary_window(
    app: AppHandle,
    window_states: &BrowserWindowStates,
    storage: StorageService,
    download_location: DownloadLocation,
    adblock_service: AdblockService,
    privacy_service: PrivacyService,
    is_private: bool,
    initial_tab: TabInfo,
    groups: Vec<TabGroup>,
) -> Result<String, String> {
    let id = PRIVATE_WINDOW_COUNTER.fetch_add(1, Ordering::Relaxed);
    let label = if is_private {
        format!("private-{id}")
    } else {
        format!("window-{id}")
    };
    let state = BrowserState::for_window(label.clone(), is_private);
    state.initialize(initial_tab.clone(), groups)?;
    window_states.insert(label.clone(), state.clone())?;
    let proxy_url = app
        .state::<TunnelRuntime>()
        .proxy_url()
        .map_err(|error| format!("could not construct local proxy URL: {error}"))?;
    let builder =
        WebviewWindowBuilder::new(&app, label.clone(), WebviewUrl::App("index.html".into()))
            .proxy_url(proxy_url)
            .on_page_load(|webview, payload| {
                let event = match payload.event() {
                    PageLoadEvent::Started => "started",
                    PageLoadEvent::Finished => "finished",
                };
                eprintln!(
                    "[browser-window:{}] chrome page {event}: {}",
                    webview.label(),
                    payload.url()
                );
            })
            .title(if is_private {
                "Eefi Browser - Private"
            } else {
                "Eefi Browser"
            })
            .inner_size(1180.0, 780.0)
            .min_inner_size(760.0, 540.0);
    let builder = if is_private {
        builder.incognito(true)
    } else {
        builder
    };
    eprintln!("[browser-window:{label}] creating chrome window");
    let window = match builder.build() {
        Ok(window) => {
            eprintln!("[browser-window:{label}] chrome window created");
            window
        }
        Err(error) => {
            window_states.remove(&label);
            return Err(format!("could not create browser window: {error}"));
        }
    };
    let initialize_result = (|| {
        let chrome_webview = app
            .get_webview(&label)
            .ok_or_else(|| "browser chrome webview was not registered".to_string())?;
        attach_tunnel_proxy_auth(&app, &chrome_webview)?;
        let parent_window = window.as_ref().window();
        let size = parent_window
            .inner_size()
            .map_err(|error| format!("could not read browser window size: {error}"))?;
        let scale = parent_window
            .scale_factor()
            .map_err(|error| format!("could not read browser window scale: {error}"))?;
        let page_url = Url::parse("about:blank")
            .map_err(|error| format!("could not construct blank page URL: {error}"))?;
        let builder = page_builder(
            app.clone(),
            state.clone(),
            storage,
            download_location,
            initial_tab.id.clone(),
            WebviewUrl::External(page_url),
        )?;
        eprintln!("[browser-window:{label}] attaching initial page webview");
        let page = parent_window
            .add_child(
                builder,
                tauri::LogicalPosition::new(0.0, 128.0),
                tauri::LogicalSize::new(
                    f64::from(size.width) / scale,
                    (f64::from(size.height) / scale - 128.0).max(1.0),
                ),
            )
            .map_err(|error| format!("could not create browser tab: {error}"))?;
        eprintln!("[browser-window:{label}] initial page webview attached");
        attach_tunnel_proxy_auth(&app, &page)?;
        adblock::attach_to_webview(&page, adblock_service, privacy_service)?;
        attach_url_history_tracking(app.clone(), &page, state.clone())?;
        attach_download_tracking(&app, &page)?;
        if initial_tab.url != "about:blank" {
            let target = safe_session_url(&initial_tab.url)?;
            page.navigate(target)
                .map_err(|error| format!("could not open initial browser page: {error}"))?;
        }
        Ok::<(), String>(())
    })();

    if let Err(error) = initialize_result {
        window_states.remove(&label);
        if let Err(close_error) = window.close() {
            eprintln!("could not close partially initialized browser window: {close_error}");
        }
        return Err(error);
    }
    Ok(label)
}

#[cfg(windows)]
fn ensure_private_webview_runtime() -> Result<(), String> {
    use webview2_com::{
        take_pwstr, Microsoft::Web::WebView2::Win32::GetAvailableCoreWebView2BrowserVersionString,
    };
    use windows::core::{PCWSTR, PWSTR};

    let mut version = PWSTR::null();
    unsafe {
        GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version).map_err(
            |error| format!("could not determine the WebView2 Runtime version: {error}"),
        )?;
    }
    let version = take_pwstr(version);
    let parsed = version
        .split('.')
        .take(4)
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "WebView2 Runtime returned an invalid version".to_string())?;
    if parsed.len() != 4 || (parsed[0], parsed[1], parsed[2], parsed[3]) < (101, 0, 1210, 39) {
        return Err(format!(
            "Private windows require WebView2 Runtime 101.0.1210.39 or newer; detected {version}"
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn ensure_private_webview_runtime() -> Result<(), String> {
    Ok(())
}

pub fn page_builder(
    app: AppHandle,
    state: BrowserState,
    storage: StorageService,
    download_location: DownloadLocation,
    tab_id: String,
    url: WebviewUrl,
) -> Result<WebviewBuilder<Wry>, String> {
    let proxy_url = app
        .state::<TunnelRuntime>()
        .proxy_url()
        .map_err(|error| format!("could not construct local proxy URL: {error}"))?;
    let label = state.page_label(&tab_id);
    let window_label = state.window_label().to_string();
    let title_window_label = window_label.clone();
    let is_private = state.is_private();
    let navigation_app = app.clone();
    let navigation_state = state.clone();
    let navigation_storage = storage.clone();
    let title_app = app.clone();
    let title_state = state.clone();
    let title_storage = storage.clone();
    let download_state = state.clone();
    let download_app = app;
    let download_storage = storage;
    let navigation_tab_id = tab_id.clone();
    let download_tab_id = tab_id.clone();
    let title_tab_id = tab_id;
    let download_location_for_hook = download_location;
    let builder = WebviewBuilder::new(label, url)
        .proxy_url(proxy_url)
        .devtools(true)
        .initialization_script_for_all_frames(DEVTOOLS_F12_SCRIPT)
        .initialization_script(crate::oneko::initialization_script());
    Ok(builder.on_page_load(move |page, payload| {
            let url = payload.url().to_string();
            let finished = matches!(payload.event(), PageLoadEvent::Finished);
            if finished && !is_http_url(&url) {
                let page = page.clone();
                let storage = navigation_storage.clone();
                let page_url = url.clone();
                tauri::async_runtime::spawn(async move {
                    let (settings, host) =
                        match crate::oneko::settings_for_url(storage, page_url).await {
                            Ok(settings) => settings,
                            Err(error) => {
                                eprintln!("could not load Oneko settings for page: {error}");
                                return;
                            }
                        };
                    let mut payload = match serde_json::to_value(settings) {
                        Ok(payload) => payload,
                        Err(error) => {
                            eprintln!("could not serialize Oneko page settings: {error}");
                            return;
                        }
                    };
                    if let (Some(host), Some(object)) = (host, payload.as_object_mut()) {
                        object.insert("siteHost".to_string(), serde_json::Value::String(host));
                    }
                    let script = format!("window.__eefiOnekoUpdate?.({payload});");
                    if let Err(error) = page.eval(&script) {
                        eprintln!("could not initialize Oneko for page: {error}");
                    }
                });
            }
            let mut title = String::new();
            let load_generation = match navigation_state.0.lock() {
                Ok(mut data) => {
                    if let Some(tab) =
                        data.tabs.iter_mut().find(|tab| tab.id == navigation_tab_id)
                    {
                        tab.url = url.clone();
                        title = tab.title.clone();
                        data.revision = data.revision.saturating_add(1);
                    }
                    let generation = data
                        .navigation_generations
                        .entry(navigation_tab_id.clone())
                        .or_default();
                    if matches!(payload.event(), PageLoadEvent::Started) {
                        *generation = generation.saturating_add(1);
                    }
                    Some(*generation)
                }
                Err(_) => {
                    eprintln!("browser tab state lock poisoned while handling navigation");
                    None
                }
            };
            queue_session_save(navigation_app.clone(), navigation_state.clone());
            if !is_private && finished && is_http_url(&url) {
                let storage = navigation_storage.clone();
                let visited_url = url.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = storage
                        .with_connection(move |connection| {
                            record_history(connection, &visited_url, &title, unix_timestamp())
                        })
                        .await
                    {
                        eprintln!("could not save page history: {error}");
                    }
                });
                if let Some(generation) = load_generation {
                    let storage = navigation_storage.clone();
                    let app = navigation_app.clone();
                    let state = navigation_state.clone();
                    let tab_id = navigation_tab_id.clone();
                    let page_label = navigation_state.page_label(&navigation_tab_id);
                    let script_url = url.clone();
                    let lookup_url = script_url.clone();
                    tauri::async_runtime::spawn(async move {
                        let scripts = match storage
                            .with_connection(move |connection| {
                                crate::extensions::enabled_scripts_for_url(
                                    connection,
                                    &lookup_url,
                                )
                            })
                            .await
                        {
                            Ok(scripts) => scripts,
                            Err(error) => {
                                eprintln!("could not load matching user scripts: {error}");
                                return;
                            }
                        };
                        for script in scripts {
                            let is_current_navigation = match state.0.lock() {
                                Ok(data) => {
                                    data.navigation_generations.get(&tab_id) == Some(&generation)
                                        && data
                                            .tabs
                                            .iter()
                                            .any(|tab| tab.id == tab_id && tab.url == script_url)
                                }
                                Err(_) => {
                                    eprintln!(
                                        "browser tab state lock poisoned before user script injection"
                                    );
                                    return;
                                }
                            };
                            if !is_current_navigation {
                                return;
                            }
                            let Some(page) = app.get_webview(&page_label) else {
                                eprintln!("page webview disappeared before user script injection");
                                return;
                            };
                            if let Err(error) = page.eval(&script.source) {
                                eprintln!(
                                    "could not run user script {}: {error}",
                                    script.id
                                );
                            }
                        }
                    });
                }
            }
            let event = PageEvent {
                tab_id: navigation_tab_id.clone(),
                url,
                title: Some(if finished { "finished" } else { "loading" }.to_string()),
            };
            if let Err(error) = navigation_app.emit_to(&window_label, "browser:navigation", event) {
                eprintln!("could not notify browser chrome of navigation: {error}");
            }
        })
        .on_document_title_changed(move |_, title| {
            let mut current_url = None;
            if let Ok(mut data) = title_state.0.lock() {
                if let Some(tab) = data.tabs.iter_mut().find(|tab| tab.id == title_tab_id) {
                    tab.title = title.clone();
                    current_url = Some(tab.url.clone());
                    data.revision = data.revision.saturating_add(1);
                }
            } else {
                eprintln!("browser tab state lock poisoned while handling title update");
            }
            queue_session_save(title_app.clone(), title_state.clone());
            if !is_private {
                if let Some(url) = current_url.filter(|url| is_http_url(url)) {
                    let storage = title_storage.clone();
                    let history_title = title.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(error) = storage
                            .with_connection(move |connection| {
                                update_latest_title(connection, &url, &history_title)
                            })
                            .await
                        {
                            eprintln!("could not update page history title: {error}");
                        }
                    });
                }
            }
            let event = PageEvent {
                tab_id: title_tab_id.clone(),
                url: String::new(),
                title: Some(title),
            };
            if let Err(error) = title_app.emit_to(&title_window_label, "browser:title", event) {
                eprintln!("could not notify browser chrome of title update: {error}");
            }
        })
        .on_download(move |_, event| match event {
            DownloadEvent::Requested { url, destination } => {
                match download_destination(&download_location_for_hook, destination) {
                    Ok(path) => {
                        let ask_where_to_save =
                            download_location_for_hook.ask_where_to_save();
                        *destination = path.clone();
                        match download_state.0.lock() {
                            Ok(mut data) => {
                                data.active_downloads.insert(download_tab_id.clone());
                            }
                            Err(_) => {
                                eprintln!("browser tab state lock poisoned while starting download");
                                return false;
                            }
                        }
                        if is_private || ask_where_to_save {
                            return true;
                        }
                        let requested_url = url.to_string();
                        let target_path = path.to_string_lossy().into_owned();
                        let storage = download_storage.clone();
                        let app = download_app.clone();
                        tauri::async_runtime::spawn(async move {
                            match storage
                                .with_connection(move |connection| {
                                    record_download_start(
                                        connection,
                                        &requested_url,
                                        &target_path,
                                        unix_timestamp(),
                                    )
                                })
                                .await
                            {
                                Ok(_) => emit_download_changed(&app),
                                Err(error) => {
                                    eprintln!("could not record download start: {error}")
                                }
                            }
                        });
                        true
                    }
                    Err(error) => {
                        eprintln!("could not prepare download destination: {error}");
                        false
                    }
                }
            }
            DownloadEvent::Finished { url, path, success } => {
                match download_state.0.lock() {
                    Ok(mut data) => {
                        data.active_downloads.remove(&download_tab_id);
                    }
                    Err(_) => eprintln!("browser tab state lock poisoned while finishing download"),
                }
                if is_private {
                    return true;
                }
                let finished_url = url.to_string();
                let finished_path = path.map(|path| path.to_string_lossy().into_owned());
                let storage = download_storage.clone();
                let app = download_app.clone();
                tauri::async_runtime::spawn(async move {
                    for attempt in 0..20 {
                        let url = finished_url.clone();
                        let path = finished_path.clone();
                        match storage
                            .with_connection(move |connection| {
                                record_download_finish(
                                    connection,
                                    &url,
                                    path.as_deref(),
                                    success,
                                    unix_timestamp(),
                                )
                            })
                            .await
                        {
                            Ok(true) => {
                                emit_download_changed(&app);
                                return;
                            }
                            Ok(false) if attempt < 19 => {
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            }
                            Ok(false) if !success => return,
                            Ok(false) => {
                                eprintln!(
                                    "download completion arrived without a matching start event"
                                );
                                return;
                            }
                            Err(error) => {
                                eprintln!("could not record download completion: {error}");
                                return;
                            }
                        }
                    }
                });
                true
            }
            _ => true,
        })
        .on_new_window(|_url, _features| NewWindowResponse::Deny)
        .incognito(is_private))
}

pub(crate) fn attach_tunnel_proxy_auth(
    app: &AppHandle,
    webview: &Webview<Wry>,
) -> Result<(), String> {
    app.state::<TunnelRuntime>().attach_to_webview(webview)
}

pub fn attach_download_tracking(app: &AppHandle, webview: &Webview<Wry>) -> Result<(), String> {
    let is_private = webview.window().label().starts_with("private-");

    #[cfg(windows)]
    {
        use std::sync::mpsc;

        use webview2_com::{
            take_pwstr, DownloadStartingEventHandler,
            Microsoft::Web::WebView2::Win32::ICoreWebView2_4,
        };
        use windows::core::{Interface, PWSTR};

        let app = app.clone();
        let window_label = webview.window().label().to_string();
        let page_label = webview.label().to_string();
        let (result_sender, result_receiver) = mpsc::sync_channel(1);
        webview
            .with_webview(move |platform| {
                let result = (|| -> Result<(), String> {
                    unsafe {
                        let core = platform
                            .controller()
                            .CoreWebView2()
                            .map_err(|error| format!("could not access WebView2: {error}"))?;
                        let core_4 = core
                            .cast::<ICoreWebView2_4>()
                            .map_err(|error| format!("WebView2 downloads are unavailable: {error}"))?;
                        let app_for_download = app.clone();
                        let event_window_label = window_label.clone();
                        let event_page_label = page_label.clone();
                        let handler = DownloadStartingEventHandler::create(Box::new(
                            move |_, args| {
                                let Some(args) = args else {
                                    return Ok(());
                                };
                                let mut cancelled = windows::core::BOOL(0);
                                args.Cancel(&mut cancelled)?;
                                if cancelled.as_bool() {
                                    return Ok(());
                                }
                                let operation = args.DownloadOperation()?;
                                let mut result_path = PWSTR::null();
                                operation.ResultFilePath(&mut result_path)?;
                                let path = take_pwstr(result_path);
                                let ask_where_to_save = app_for_download
                                    .state::<DownloadLocation>()
                                    .inner()
                                    .ask_where_to_save();
                                if path.is_empty() {
                                    if ask_where_to_save {
                                        eprintln!("WebView2 did not provide a suggested download path");
                                        if let Err(error) = args.SetCancel(true) {
                                            eprintln!("could not cancel download without a suggested path: {error}");
                                        }
                                    }
                                    return Ok(());
                                }
                                let runtime = app_for_download.state::<DownloadRuntime>().inner().clone();
                                let path_key = Arc::new(Mutex::new(path.clone()));
                                if !is_private {
                                    let operation_id = match runtime
                                        .register(path.clone(), event_page_label.clone())
                                    {
                                        Ok(id) => id,
                                        Err(error) => {
                                            eprintln!("could not track active download: {error}");
                                            if ask_where_to_save {
                                                if let Err(cancel_error) = args.SetCancel(true) {
                                                    eprintln!("could not cancel untracked download: {cancel_error}");
                                                }
                                            }
                                            return Ok(());
                                        }
                                    };
                                    retain_download_operation(operation_id.clone(), &operation);
                                    if let Err(error) = attach_download_operation_handlers(
                                        app_for_download.clone(),
                                        runtime.clone(),
                                        &operation,
                                        operation_id.clone(),
                                        path_key.clone(),
                                    ) {
                                        eprintln!("could not attach download progress handlers: {error}");
                                        release_download_operation(&operation_id);
                                        let _ = runtime.remove(&path);
                                    }
                                }
                                if ask_where_to_save {
                                    let mut uri = PWSTR::null();
                                    if let Err(error) = operation.Uri(&mut uri) {
                                        eprintln!("could not read download URL for save prompt: {error}");
                                        if let Err(cancel_error) = args.SetCancel(true) {
                                            eprintln!("could not cancel download without URL: {cancel_error}");
                                        }
                                        return Ok(());
                                    }
                                    let info = DownloadPromptInfo {
                                        url: take_pwstr(uri),
                                        suggested_path: path.clone(),
                                        is_private,
                                    };
                                    let deferral = match args.GetDeferral() {
                                        Ok(deferral) => deferral,
                                        Err(error) => {
                                            eprintln!("could not defer download save request: {error}");
                                            if let Err(cancel_error) = args.SetCancel(true) {
                                                eprintln!("could not cancel download without save prompt: {cancel_error}");
                                            }
                                            return Ok(());
                                        }
                                    };
                                    let prompt_id = match runtime.register_prompt(
                                        info.clone(),
                                        event_page_label.clone(),
                                        (!is_private).then_some(path_key),
                                    ) {
                                        Ok(prompt_id) => prompt_id,
                                        Err(error) => {
                                            eprintln!("could not retain download save request: {error}");
                                            if let Err(cancel_error) = args.SetCancel(true) {
                                                eprintln!("could not cancel download without save prompt: {cancel_error}");
                                            }
                                            if let Err(complete_error) = deferral.Complete() {
                                                eprintln!("could not complete download save request after retaining it failed: {complete_error}");
                                            }
                                            return Ok(());
                                        }
                                    };
                                    retain_download_save_prompt(
                                        prompt_id.clone(),
                                        &args,
                                        &deferral,
                                    );
                                    let event = DownloadSavePromptEvent {
                                        prompt_id: prompt_id.clone(),
                                        url: info.url,
                                        suggested_path: info.suggested_path,
                                    };
                                    if let Err(error) = app_for_download.emit_to(
                                        &event_window_label,
                                        "browser:download-save-prompt",
                                        event,
                                    ) {
                                        eprintln!("could not request a download destination: {error}");
                                        if let Err(cancel_error) =
                                            resolve_download_prompt_on_current_thread(
                                                &runtime,
                                                &prompt_id,
                                                None,
                                            )
                                        {
                                            eprintln!(
                                                "could not cancel download after save prompt failed: {cancel_error}"
                                            );
                                        }
                                    }
                                }
                                Ok(())
                            },
                        ));
                        let mut token = 0;
                        core_4
                            .add_DownloadStarting(&handler, &mut token)
                            .map_err(|error| {
                                format!("could not register WebView2 download handler: {error}")
                            })?;
                    }
                    Ok(())
                })();
                if result_sender.send(result).is_err() {
                    eprintln!("could not return WebView2 download tracking setup result");
                }
            })
            .map_err(|error| format!("could not access native webview: {error}"))?;
        result_receiver.recv().map_err(|error| {
            format!("could not receive WebView2 download tracking setup result: {error}")
        })?
    }

    #[cfg(not(windows))]
    {
        let _ = (app, is_private);
        Ok(())
    }
}

#[tauri::command]
pub async fn resolve_download_save_path(
    app: AppHandle,
    prompt_id: String,
    path: Option<String>,
    storage: State<'_, StorageService>,
    runtime: State<'_, DownloadRuntime>,
) -> Result<(), String> {
    let prompt = runtime.prompt_info(&prompt_id)?;
    if let Some(path) = path.as_deref() {
        if path.len() > 4096 || !Path::new(path).is_absolute() {
            resolve_download_prompt(&app, &runtime, &prompt_id, None).await?;
            return Err("The selected download location is invalid.".to_string());
        }
        if !prompt.is_private {
            let url = prompt.url.clone();
            let target_path = path.to_string();
            if let Err(error) = storage
                .with_connection(move |connection| {
                    record_download_start(connection, &url, &target_path, unix_timestamp())
                })
                .await
            {
                if let Err(cancel_error) =
                    resolve_download_prompt(&app, &runtime, &prompt_id, None).await
                {
                    eprintln!(
                        "could not cancel download after saving its record failed: {cancel_error}"
                    );
                }
                return Err(error);
            }
        }
    }

    resolve_download_prompt(&app, &runtime, &prompt_id, path.clone()).await?;
    if path.is_some() && !prompt.is_private {
        emit_download_changed(&app);
    }
    Ok(())
}

fn remove_cancelled_download_file(path: &Path) -> Result<(), String> {
    for attempt in 0..5 {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) if attempt < 4 && error.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                return Err(format!(
                    "could not delete canceled download file {}: {error}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn delete_cancelled_download_file(path: String) {
    tauri::async_runtime::spawn(async move {
        let result = tauri::async_runtime::spawn_blocking(move || {
            remove_cancelled_download_file(Path::new(&path))
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("{error}"),
            Err(error) => eprintln!("canceled-download cleanup worker failed: {error}"),
        }
    });
}

#[cfg(windows)]
fn attach_download_operation_handlers(
    app: AppHandle,
    runtime: DownloadRuntime,
    operation: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2DownloadOperation,
    operation_id: String,
    path_key: Arc<Mutex<String>>,
) -> Result<(), String> {
    use webview2_com::{
        BytesReceivedChangedEventHandler,
        Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED, COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS,
        },
        StateChangedEventHandler,
    };

    unsafe {
        let bytes_app = app.clone();
        let bytes_runtime = runtime.clone();
        let bytes_path_key = path_key.clone();
        let bytes_handler = BytesReceivedChangedEventHandler::create(Box::new(move |sender, _| {
            let Some(operation) = sender else {
                return Ok(());
            };
            let path = match bytes_path_key.lock() {
                Ok(path) => path.clone(),
                Err(_) => {
                    eprintln!("download path state lock is poisoned");
                    return Ok(());
                }
            };
            let mut bytes_received = 0;
            let mut total_bytes = 0;
            operation.BytesReceived(&mut bytes_received)?;
            operation.TotalBytesToReceive(&mut total_bytes)?;
            match bytes_runtime.update_progress(
                &path,
                bytes_received.max(0) as u64,
                (total_bytes > 0).then_some(total_bytes as u64),
            ) {
                Ok(Some(progress)) => {
                    if let Err(error) = bytes_app.emit("browser:download-progress", progress) {
                        eprintln!("could not notify browser chrome of download progress: {error}");
                    }
                }
                Ok(None) => {}
                Err(error) => eprintln!("could not update download progress: {error}"),
            }
            Ok(())
        }));
        let mut bytes_token = 0;
        operation
            .add_BytesReceivedChanged(&bytes_handler, &mut bytes_token)
            .map_err(|error| format!("could not register download progress handler: {error}"))?;

        let state_app = app;
        let state_runtime = runtime;
        let state_operation_id = operation_id;
        let state_path_key = path_key;
        let state_handler = StateChangedEventHandler::create(Box::new(move |sender, _| {
            let Some(operation) = sender else {
                return Ok(());
            };
            let mut state = Default::default();
            operation.State(&mut state)?;
            if state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
                return Ok(());
            }
            let path = match state_path_key.lock() {
                Ok(path) => path.clone(),
                Err(_) => {
                    eprintln!("download path state lock is poisoned");
                    return Ok(());
                }
            };
            let canceled_file = match state_runtime
                .take_completion(&path, state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED)
            {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("could not clear completed download state: {error}");
                    None
                }
            };
            release_download_operation(&state_operation_id);
            if let Some(path) = canceled_file {
                delete_cancelled_download_file(path);
            }
            let mut bytes_received = 0;
            let mut total_bytes = 0;
            operation.BytesReceived(&mut bytes_received)?;
            operation.TotalBytesToReceive(&mut total_bytes)?;
            let progress = DownloadProgress {
                path,
                bytes_received: bytes_received.max(0) as u64,
                total_bytes: (total_bytes > 0).then_some(total_bytes as u64),
                paused: false,
            };
            if let Err(error) = state_app.emit("browser:download-progress", progress) {
                eprintln!("could not notify browser chrome of download completion: {error}");
            }
            if state != COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                if let Err(error) = state_app.emit("browser:downloads-updated", ()) {
                    eprintln!("could not notify browser chrome of interrupted download: {error}");
                }
            }
            Ok(())
        }));
        let mut state_token = 0;
        operation
            .add_StateChanged(&state_handler, &mut state_token)
            .map_err(|error| format!("could not register download state handler: {error}"))?;
    }
    Ok(())
}

#[tauri::command]
pub fn list_tabs(
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<Vec<TabInfo>, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    list_tabs_for_state(&state)
}

fn list_tabs_for_state(state: &BrowserState) -> Result<Vec<TabInfo>, String> {
    let data = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?;
    Ok(data.tabs.clone())
}

fn tab_state_snapshot_for_state(state: &BrowserState) -> Result<TabStateSnapshot, String> {
    let data = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?;
    Ok(TabStateSnapshot {
        tabs: data.tabs.clone(),
        active_tab_id: data.active_tab_id.clone(),
    })
}

#[tauri::command]
pub fn tab_groups_list(
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<Vec<TabGroup>, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let data = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?;
    Ok(data.groups.clone())
}

#[tauri::command]
pub fn tab_group_create(
    app: AppHandle,
    webview: Webview<Wry>,
    name: String,
    color: String,
    tab_ids: Vec<String>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<TabGroup, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let (name, color) = validate_group_details(&name, &color)?;
    if tab_ids.is_empty() || tab_ids.len() > 100 {
        return Err("Select between one and 100 tabs for a new group.".to_string());
    }
    let unique_tab_ids = tab_ids.iter().collect::<std::collections::HashSet<_>>();
    if unique_tab_ids.len() != tab_ids.len() {
        return Err("A tab can only be selected once for a group.".to_string());
    }
    for tab_id in &tab_ids {
        validate_tab_id(tab_id)?;
    }

    let group = {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        if data.groups.len() >= 64 {
            return Err("Only 64 tab groups can be created in one window.".to_string());
        }
        if tab_ids
            .iter()
            .any(|id| !data.tabs.iter().any(|tab| &tab.id == id))
        {
            return Err("A selected tab no longer exists.".to_string());
        }
        let group_id = data.next_group_id.to_string();
        data.next_group_id = data
            .next_group_id
            .checked_add(1)
            .ok_or_else(|| "tab group identifier space is exhausted".to_string())?;
        for tab in &mut data.tabs {
            if tab_ids.contains(&tab.id) {
                tab.group_id = Some(group_id.clone());
            }
        }
        let group = TabGroup {
            id: group_id,
            name,
            color,
        };
        data.groups.push(group.clone());
        data.revision = data.revision.saturating_add(1);
        group
    };
    queue_session_save(app, state);
    Ok(group)
}

#[tauri::command]
pub fn tab_group_update(
    app: AppHandle,
    webview: Webview<Wry>,
    group_id: String,
    name: String,
    color: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<TabGroup, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    validate_group_id(&group_id)?;
    let (name, color) = validate_group_details(&name, &color)?;
    let group = {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let group = data
            .groups
            .iter_mut()
            .find(|group| group.id == group_id)
            .ok_or_else(|| "tab group no longer exists".to_string())?;
        group.name = name;
        group.color = color;
        let group = group.clone();
        data.revision = data.revision.saturating_add(1);
        group
    };
    queue_session_save(app, state);
    Ok(group)
}

#[tauri::command]
pub fn tab_group_assign(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    group_id: Option<String>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        assign_tab_to_group(&mut data, &tab_id, group_id.as_deref())?;
    }
    queue_session_save(app, state);
    Ok(())
}

#[tauri::command]
pub fn tab_group_delete(
    app: AppHandle,
    webview: Webview<Wry>,
    group_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    validate_group_id(&group_id)?;
    {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let previous_count = data.groups.len();
        data.groups.retain(|group| group.id != group_id);
        if data.groups.len() == previous_count {
            return Err("tab group no longer exists".to_string());
        }
        for tab in &mut data.tabs {
            if tab.group_id.as_deref() == Some(&group_id) {
                tab.group_id = None;
            }
        }
        data.revision = data.revision.saturating_add(1);
    }
    queue_session_save(app, state);
    Ok(())
}

#[tauri::command]
pub fn active_tab_id(
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<Option<String>, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let data = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?;
    Ok(data.active_tab_id.clone())
}

#[tauri::command]
pub fn toggle_page_devtools(webview: Webview<Wry>) -> Result<(), String> {
    if !is_page_webview_label(webview.label()) {
        return Err("DevTools can only be toggled for a page webview".to_string());
    }
    if webview.is_devtools_open() {
        webview.close_devtools();
    } else {
        webview.open_devtools();
    }
    Ok(())
}

#[tauri::command]
pub fn open_find_bar(app: AppHandle, webview: Webview<Wry>) -> Result<(), String> {
    if !is_page_webview_label(webview.label()) {
        return Err("Find-in-page can only be opened by a page webview".to_string());
    }
    app.emit_to(webview.window().label(), "browser:find-open", ())
        .map_err(|error| format!("could not open find-in-page: {error}"))
}

#[tauri::command]
pub fn open_reopen_closed_tab(app: AppHandle, webview: Webview<Wry>) -> Result<(), String> {
    if !is_page_webview_label(webview.label()) {
        return Err("reopen-closed-tab can only be requested by a page webview".to_string());
    }
    app.emit_to(webview.window().label(), "browser:reopen-closed-tab", ())
        .map_err(|error| format!("could not request reopening a closed tab: {error}"))
}

pub fn attach_url_history_tracking(
    app: AppHandle,
    webview: &Webview<Wry>,
    state: BrowserState,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::sync::mpsc;

        use webview2_com::{take_pwstr, HistoryChangedEventHandler};
        use windows::core::PWSTR;

        let label = webview.label().to_string();
        let window_label = webview.window().label().to_string();
        let (result_sender, result_receiver) = mpsc::sync_channel(1);
        webview
            .with_webview(move |platform| {
                let result = (|| -> Result<(), String> {
                    unsafe {
                        let core = platform
                            .controller()
                            .CoreWebView2()
                            .map_err(|error| format!("could not access WebView2: {error}"))?;
                        let event_app = app.clone();
                        let event_state = state.clone();
                        let event_label = label.clone();
                        let event_window_label = window_label.clone();
                        let handler = HistoryChangedEventHandler::create(Box::new(
                            move |sender, _args| {
                                let Some(core) = sender else {
                                    return Ok(());
                                };
                                let mut source = PWSTR::null();
                                core.Source(&mut source)?;
                                let source = take_pwstr(source);
                                let Ok(url) = Url::parse(&source) else {
                                    return Ok(());
                                };
                                if !is_http_url(url.as_str()) {
                                    return Ok(());
                                }
                                let url = url.to_string();
                                let tab_id = {
                                    let mut data = match event_state.0.lock() {
                                        Ok(data) => data,
                                        Err(_) => {
                                            eprintln!(
                                                "browser tab state lock poisoned while handling URL change"
                                            );
                                            return Ok(());
                                        }
                                    };
                                    let Some(tab_id) = data
                                        .tabs
                                        .iter()
                                        .find(|tab| event_state.page_label(&tab.id) == event_label)
                                        .map(|tab| tab.id.clone())
                                    else {
                                        return Ok(());
                                    };
                                    match update_tab_url(&mut data, &tab_id, url.clone()) {
                                        Ok(true) => tab_id,
                                        Ok(false) => return Ok(()),
                                        Err(error) => {
                                            eprintln!("could not update tab URL: {error}");
                                            return Ok(());
                                        }
                                    }
                                };
                                queue_session_save(event_app.clone(), event_state.clone());
                                if let Err(error) = event_app.emit_to(
                                    &event_window_label,
                                    "browser:url-changed",
                                    PageEvent {
                                        tab_id,
                                        url,
                                        title: None,
                                    },
                                ) {
                                    eprintln!(
                                        "could not notify browser chrome of URL change: {error}"
                                    );
                                }
                                Ok(())
                            },
                        ));
                        let mut token = 0;
                        core.add_HistoryChanged(&handler, &mut token)
                            .map_err(|error| {
                                format!("could not register WebView2 history handler: {error}")
                            })?;
                    }
                    Ok(())
                })();
                if result_sender.send(result).is_err() {
                    eprintln!("could not return WebView2 URL tracking setup result");
                }
            })
            .map_err(|error| format!("could not access native webview: {error}"))?;
        result_receiver.recv().map_err(|error| {
            format!("could not receive WebView2 URL tracking setup result: {error}")
        })?
    }

    #[cfg(not(windows))]
    {
        let _ = (app, webview, state);
        Ok(())
    }
}

#[tauri::command]
pub async fn find_in_page(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    query: String,
    request_id: u64,
    direction: i32,
    start_new_search: bool,
    restore_page_focus: bool,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    if is_page_webview_label(webview.label()) {
        return Err("find-in-page can only be controlled by browser chrome".to_string());
    }
    validate_tab_id(&tab_id)?;
    validate_find_query(&query)?;
    if request_id == 0 {
        return Err("invalid find-in-page request identifier".to_string());
    }
    if !matches!(direction, -1..=1) {
        return Err("invalid find-in-page direction".to_string());
    }
    if restore_page_focus && !query.is_empty() {
        return Err("page focus can only be restored after clearing the search".to_string());
    }

    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let tab_is_sleeping = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?
        .tabs
        .iter()
        .find(|tab| tab.id == tab_id)
        .ok_or_else(|| "tab does not exist".to_string())?
        .sleeping;
    if tab_is_sleeping {
        return Err("cannot search a sleeping tab".to_string());
    }
    let view = get_tab_view(&app, &tab_id, &state)?;
    #[cfg(windows)]
    let window_label = webview.window().label().to_string();

    #[cfg(windows)]
    {
        use std::{sync::mpsc, time::Duration};

        use webview2_com::{
            FindStartCompletedHandler,
            Microsoft::Web::WebView2::Win32::{ICoreWebView2Environment15, ICoreWebView2_28},
        };
        use windows::core::{Interface, HSTRING};

        let (sender, receiver) = mpsc::sync_channel(1);
        let setup_sender = sender.clone();
        let completion_app = app.clone();
        let completion_window = window_label.clone();
        let completion_tab = tab_id.clone();
        let completion_query = query.clone();
        view.with_webview(move |platform| {
            let setup_result = (|| -> Result<(), String> {
                unsafe {
                    let core = platform
                        .controller()
                        .CoreWebView2()
                        .map_err(|error| format!("could not access WebView2: {error}"))?;
                    let find = core
                        .cast::<ICoreWebView2_28>()
                        .map_err(|error| {
                            format!(
                                "find-in-page requires a newer WebView2 Runtime: {error}"
                            )
                        })?
                        .Find()
                        .map_err(|error| format!("could not initialize find-in-page: {error}"))?;

                    if query.is_empty() {
                        find.Stop()
                            .map_err(|error| format!("could not stop find-in-page: {error}"))?;
                        completion_app
                            .emit_to(
                                &completion_window,
                                "browser:find-result",
                                FindResultEvent {
                                    tab_id: completion_tab,
                                    query: String::new(),
                                    request_id,
                                    match_count: 0,
                                    active_match_index: -1,
                                    error: None,
                                },
                            )
                            .map_err(|error| format!("could not update find-in-page: {error}"))?;
                    } else if direction == 0 || start_new_search {
                        let options = platform
                            .environment()
                            .cast::<ICoreWebView2Environment15>()
                            .map_err(|error| {
                                format!(
                                    "find-in-page requires a newer WebView2 Runtime: {error}"
                                )
                            })?
                            .CreateFindOptions()
                            .map_err(|error| {
                                format!("could not create find-in-page options: {error}")
                            })?;
                        options
                            .SetFindTerm(&HSTRING::from(query.as_str()))
                            .map_err(|error| format!("could not set search text: {error}"))?;
                        options
                            .SetIsCaseSensitive(false)
                            .map_err(|error| format!("could not configure text search: {error}"))?;
                        options
                            .SetShouldHighlightAllMatches(true)
                            .map_err(|error| {
                                format!("could not configure match highlighting: {error}")
                            })?;
                        options
                            .SetSuppressDefaultFindDialog(true)
                            .map_err(|error| format!("could not configure find-in-page: {error}"))?;

                        let callback_app = completion_app.clone();
                        let callback_window = completion_window.clone();
                        let callback_tab = completion_tab.clone();
                        let callback_query = completion_query.clone();
                        let callback_request_id = request_id;
                        let callback_find = find.clone();
                        let handler = FindStartCompletedHandler::create(Box::new(move |result| {
                            let event = match result {
                                Ok(()) => {
                                    let navigation_result = match direction {
                                        1 => callback_find.FindNext(),
                                        -1 => callback_find.FindPrevious(),
                                        _ => Ok(()),
                                    };
                                    navigation_result
                                        .map_err(|error| {
                                            format!("could not navigate search matches: {error}")
                                        })
                                        .and_then(|()| {
                                            let mut match_count = 0;
                                            let mut active_match_index = -1;
                                            callback_find.MatchCount(&mut match_count).map_err(
                                                |error| {
                                                    format!(
                                                        "could not read search match count: {error}"
                                                    )
                                                },
                                            )?;
                                            callback_find
                                                .ActiveMatchIndex(&mut active_match_index)
                                                .map_err(|error| {
                                                    format!(
                                                        "could not read active search match: {error}"
                                                    )
                                                })?;
                                            Ok(FindResultEvent {
                                                tab_id: callback_tab.clone(),
                                                query: callback_query.clone(),
                                                request_id: callback_request_id,
                                                match_count,
                                                active_match_index,
                                                error: None,
                                            })
                                        })
                                }
                                Err(error) => Err(format!("find-in-page failed: {error}")),
                            };
                            let event = event.unwrap_or_else(|error| FindResultEvent {
                                tab_id: callback_tab,
                                query: callback_query,
                                request_id: callback_request_id,
                                match_count: 0,
                                active_match_index: -1,
                                error: Some(error),
                            });
                            if let Err(error) =
                                callback_app.emit_to(&callback_window, "browser:find-result", event)
                            {
                                eprintln!(
                                    "could not notify browser chrome about find results: {error}"
                                );
                            }
                            Ok(())
                        }));
                        find.Start(&options, &handler)
                            .map_err(|error| format!("could not start find-in-page: {error}"))?;
                    } else {
                        let navigation_result = if direction > 0 {
                            find.FindNext()
                        } else {
                            find.FindPrevious()
                        };
                        navigation_result
                            .map_err(|error| format!("could not navigate search matches: {error}"))?;

                        let mut match_count = 0;
                        let mut active_match_index = -1;
                        find.MatchCount(&mut match_count)
                            .map_err(|error| format!("could not read search match count: {error}"))?;
                        find.ActiveMatchIndex(&mut active_match_index).map_err(|error| {
                            format!("could not read active search match: {error}")
                        })?;
                        completion_app
                            .emit_to(
                                &completion_window,
                                "browser:find-result",
                                FindResultEvent {
                                    tab_id: completion_tab,
                                    query: completion_query,
                                    request_id,
                                    match_count,
                                    active_match_index,
                                    error: None,
                                },
                            )
                            .map_err(|error| {
                                format!("could not update find-in-page results: {error}")
                            })?;
                    }
                }
                Ok(())
            })();
            let _ = setup_sender.send(setup_result);
        })
        .map_err(|error| format!("could not access browser webview: {error}"))?;

        tauri::async_runtime::spawn_blocking(move || {
            receiver
                .recv_timeout(Duration::from_secs(10))
                .map_err(|error| format!("timed out setting up find-in-page: {error}"))?
        })
        .await
        .map_err(|error| format!("find-in-page worker failed: {error}"))??;
        if restore_page_focus {
            view.set_focus()
                .map_err(|error| format!("could not return focus to the page: {error}"))?;
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = (view, query, request_id, direction, restore_page_focus);
        Err("find-in-page is supported on Windows only".to_string())
    }
}

fn validate_find_query(query: &str) -> Result<(), String> {
    if query.len() > 512 {
        return Err("search text must be 512 bytes or fewer".to_string());
    }
    Ok(())
}

#[tauri::command]
pub fn toggle_devtools(
    app: AppHandle,
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let active_id = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?
        .active_tab_id
        .clone()
        .ok_or_else(|| "there is no active tab to inspect".to_string())?;
    let page = get_tab_view(&app, &active_id, &state)?;
    if page.is_devtools_open() {
        page.close_devtools();
    } else {
        page.open_devtools();
    }
    Ok(())
}

#[tauri::command]
pub async fn open_page_print_dialog(webview: Webview<Wry>) -> Result<(), String> {
    if !is_page_webview_label(webview.label()) {
        return Err("printing from page content is only allowed for a page webview".to_string());
    }
    show_print_ui(webview).await
}

#[tauri::command]
pub fn toggle_reader_mode(
    app: AppHandle,
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    if is_page_webview_label(webview.label()) {
        return Err("Reader Mode can only be toggled from browser chrome.".to_string());
    }
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let (tab_id, tab_url, sleeping) = {
        let data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let tab_id = data
            .active_tab_id
            .clone()
            .ok_or_else(|| "there is no active tab for Reader Mode.".to_string())?;
        let tab = data
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .ok_or_else(|| "the active tab does not exist".to_string())?;
        (tab_id, tab.url.clone(), tab.sleeping)
    };
    if !is_http_url(&tab_url) {
        return Err("Reader Mode is available on HTTP and HTTPS pages.".to_string());
    }
    if sleeping {
        return Err("Wake the sleeping tab before using Reader Mode.".to_string());
    }
    let page = get_tab_view(&app, &tab_id, &state)?;
    page.eval(READER_MODE_SCRIPT)
        .map_err(|error| format!("could not toggle Reader Mode: {error}"))
}

#[tauri::command]
pub async fn print_page(
    app: AppHandle,
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    if is_page_webview_label(webview.label()) {
        return Err("print can only be started from browser chrome".to_string());
    }
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let tab_id = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?
        .active_tab_id
        .clone()
        .ok_or_else(|| "there is no active tab to print".to_string())?;
    let page = get_awake_tab_view(&app, &tab_id, &state)?;
    show_print_ui(page).await
}

#[tauri::command]
pub async fn save_page_as_pdf(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    file_path: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<String, String> {
    if is_page_webview_label(webview.label()) {
        return Err("saving a PDF can only be started from browser chrome".to_string());
    }
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let page = get_awake_tab_view(&app, &tab_id, &state)?;
    let pdf_path = validate_pdf_output_path(&file_path)?;
    let path_text = pdf_path
        .to_str()
        .ok_or_else(|| "the selected PDF path is not a valid Windows path".to_string())?
        .to_string();

    #[cfg(windows)]
    {
        use std::{sync::mpsc, time::Duration};

        use webview2_com::{
            Microsoft::Web::WebView2::Win32::{ICoreWebView2Environment6, ICoreWebView2_7},
            PrintToPdfCompletedHandler,
        };
        use windows::core::{Interface, HSTRING};

        let output_path = HSTRING::from(path_text.clone());
        let (setup_sender, setup_receiver) = mpsc::sync_channel(1);
        let (completion_sender, completion_receiver) = mpsc::sync_channel(1);
        let callback_sender = completion_sender.clone();
        page.with_webview(move |platform| {
            let setup_result = (|| -> Result<(), String> {
                unsafe {
                    let core = platform
                        .controller()
                        .CoreWebView2()
                        .map_err(|error| format!("could not access WebView2: {error}"))?;
                    let environment = platform
                        .environment()
                        .cast::<ICoreWebView2Environment6>()
                        .map_err(|error| {
                            format!("Save as PDF requires a newer WebView2 Runtime: {error}")
                        })?;
                    let settings = environment
                        .CreatePrintSettings()
                        .map_err(|error| format!("could not create PDF print settings: {error}"))?;
                    settings
                        .SetShouldPrintBackgrounds(true)
                        .map_err(|error| format!("could not set PDF print settings: {error}"))?;
                    let handler =
                        PrintToPdfCompletedHandler::create(Box::new(move |result, succeeded| {
                            let result = result
                                .map_err(|error| {
                                    format!("WebView2 could not save the PDF: {error}")
                                })
                                .and_then(|()| {
                                    if succeeded {
                                        Ok(())
                                    } else {
                                        Err("WebView2 did not finish saving the PDF.".to_string())
                                    }
                                });
                            let _ = callback_sender.send(result);
                            Ok(())
                        }));
                    core.cast::<ICoreWebView2_7>()
                        .map_err(|error| {
                            format!("Save as PDF requires a newer WebView2 Runtime: {error}")
                        })?
                        .PrintToPdf(&output_path, &settings, &handler)
                        .map_err(|error| format!("could not start saving the PDF: {error}"))?;
                }
                Ok(())
            })();
            let _ = setup_sender.send(setup_result);
        })
        .map_err(|error| format!("could not access browser webview: {error}"))?;

        tauri::async_runtime::spawn_blocking(move || {
            setup_receiver
                .recv_timeout(Duration::from_secs(10))
                .map_err(|error| format!("timed out starting PDF export: {error}"))?
        })
        .await
        .map_err(|error| format!("PDF setup worker failed: {error}"))??;

        tauri::async_runtime::spawn_blocking(move || {
            completion_receiver
                .recv_timeout(Duration::from_secs(120))
                .map_err(|error| format!("timed out waiting for PDF export: {error}"))?
        })
        .await
        .map_err(|error| format!("PDF export worker failed: {error}"))??;

        Ok(path_text)
    }

    #[cfg(not(windows))]
    {
        let _ = (page, path_text);
        Err("Save as PDF is only supported on Windows WebView2.".to_string())
    }
}

async fn show_print_ui(page: Webview<Wry>) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::{sync::mpsc, time::Duration};

        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_16, COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER,
        };
        use windows::core::Interface;

        let (sender, receiver) = mpsc::sync_channel(1);
        let callback_sender = sender.clone();
        page.with_webview(move |platform| {
            let result = unsafe {
                platform
                    .controller()
                    .CoreWebView2()
                    .map_err(|error| format!("could not access WebView2: {error}"))
                    .and_then(|core| {
                        core.cast::<ICoreWebView2_16>()
                            .map_err(|error| {
                                format!("printing requires a newer WebView2 Runtime: {error}")
                            })?
                            .ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER)
                            .map_err(|error| format!("could not open print dialog: {error}"))
                    })
            };
            let _ = callback_sender.send(result);
        })
        .map_err(|error| format!("could not access browser webview: {error}"))?;

        tauri::async_runtime::spawn_blocking(move || {
            receiver
                .recv_timeout(Duration::from_secs(10))
                .map_err(|error| format!("timed out opening print dialog: {error}"))?
        })
        .await
        .map_err(|error| format!("print dialog worker failed: {error}"))??;

        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = page;
        Err("Printing is only supported on Windows WebView2.".to_string())
    }
}

#[tauri::command]
pub async fn restore_session(
    app: AppHandle,
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<Vec<TabInfo>, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    adblock::ensure_preferences_loaded(storage.inner(), adblock.inner()).await?;
    privacy::ensure_preferences_loaded(storage.inner(), privacy.inner()).await?;
    privacy::ensure_site_permissions_loaded(storage.inner(), privacy.inner()).await?;
    if !state.persists_session() {
        return list_tabs_for_state(&state);
    }
    {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        if data.restore_attempted {
            return Ok(data.tabs.clone());
        }
        data.restore_attempted = true;
    }

    let mut saved_session = storage
        .with_connection(|connection| load_session(connection))
        .await?;
    saved_session.tabs.truncate(100);
    saved_session.groups.truncate(64);
    for group in &saved_session.groups {
        validate_group_id(&group.id)?;
        validate_group_details(&group.name, &group.color)?;
    }
    let group_ids = saved_session
        .groups
        .iter()
        .map(|group| group.id.clone())
        .collect::<std::collections::HashSet<_>>();
    for tab in &mut saved_session.tabs {
        if tab
            .group_id
            .as_ref()
            .is_some_and(|group_id| !group_ids.contains(group_id))
        {
            tab.group_id = None;
        }
    }
    {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        data.groups = saved_session
            .groups
            .iter()
            .map(|group| TabGroup {
                id: group.id.clone(),
                name: group.name.clone(),
                color: group.color.clone(),
            })
            .collect();
        data.revision = data.revision.max(saved_session.revision);
        data.next_group_id = saved_session
            .groups
            .iter()
            .filter_map(|group| group.id.parse::<u64>().ok())
            .max()
            .unwrap_or_default()
            .saturating_add(1)
            .max(1);
    }
    if saved_session.tabs.is_empty() {
        return list_tabs_for_state(&state);
    }

    let active_position = saved_session
        .tabs
        .iter()
        .position(|tab| tab.active)
        .unwrap_or_default();
    let mut restored_tabs: Vec<(usize, String)> = Vec::new();
    let first = &saved_session.tabs[0];
    match safe_session_url(&first.url) {
        Ok(first_url) => {
            let navigate_result = if first_url.as_str() == "about:blank" {
                Ok(())
            } else {
                match app.get_webview(&state.page_label("1")) {
                    Some(webview) => webview
                        .navigate(first_url.clone())
                        .map_err(|error| format!("could not restore initial tab: {error}")),
                    None => Err("initial browser tab webview is missing".to_string()),
                }
            };
            match navigate_result {
                Ok(()) => {
                    {
                        let mut data = state
                            .0
                            .lock()
                            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
                        let tab = data
                            .tabs
                            .iter_mut()
                            .find(|tab| tab.id == "1")
                            .ok_or_else(|| "initial browser tab is missing".to_string())?;
                        tab.title = first.title.chars().take(512).collect();
                        tab.url = first_url.to_string();
                        tab.group_id = first.group_id.clone();
                        data.revision = data.revision.saturating_add(1);
                    }
                    restored_tabs.push((0, "1".to_string()));
                }
                Err(error) => eprintln!(
                    "could not restore saved tab at position 0 ({:?}); skipping tab: {error}",
                    first.title
                ),
            }
        }
        Err(error) => eprintln!(
            "could not restore saved tab at position 0 ({:?}); skipping tab: {error}",
            first.title
        ),
    }

    for (position, saved) in saved_session.tabs.iter().enumerate().skip(1) {
        let url = match safe_session_url(&saved.url) {
            Ok(url) => url,
            Err(error) => {
                eprintln!(
                    "could not restore saved tab at position {position} ({:?}); skipping tab: {error}",
                    saved.title
                );
                continue;
            }
        };
        match create_tab_internal(
            app.clone(),
            state.clone(),
            storage.inner().clone(),
            download_location.inner().clone(),
            adblock.inner().clone(),
            privacy.inner().clone(),
            url,
            saved.title.chars().take(512).collect(),
            saved.group_id.clone(),
        )
        .await
        {
            Ok(tab) => restored_tabs.push((position, tab.id)),
            Err(error) => eprintln!(
                "could not restore saved tab at position {position} ({:?}); skipping tab: {error}",
                saved.title
            ),
        }
    }
    if let Some(selected_id) = restored_tab_id(&restored_tabs, active_position) {
        if let Err(error) = activate_tab_internal(
            &app,
            &selected_id,
            &state,
            storage.inner(),
            download_location.inner(),
            adblock.inner(),
            privacy.inner(),
        ) {
            eprintln!(
                "could not activate restored tab {selected_id}; skipping active-tab selection: {error}"
            );
        }
    }
    queue_session_save(app, state.clone());
    list_tabs_for_state(&state)
}

#[tauri::command]
pub fn set_page_content_visible(
    app: AppHandle,
    webview: Webview<Wry>,
    visible: bool,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let active_id = {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        data.page_visible = visible;
        data.active_tab_id.clone()
    };
    if let Some(active_id) = active_id {
        let view = app
            .get_webview(&state.page_label(&active_id))
            .ok_or_else(|| "active tab webview does not exist".to_string())?;
        if visible {
            view.show()
                .map_err(|error| format!("could not show active page: {error}"))?;
        } else {
            view.hide()
                .map_err(|error| format!("could not hide active page: {error}"))?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn reopen_closed_tab(
    app: AppHandle,
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<Option<TabInfo>, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let (closed_tab, group_id) = {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let Some(closed_tab) = data.closed_tabs.pop() else {
            return Ok(None);
        };
        let group_id = closed_tab
            .group_id
            .as_ref()
            .filter(|group_id| data.groups.iter().any(|group| &group.id == *group_id))
            .cloned();
        (closed_tab, group_id)
    };
    let url = match safe_session_url(&closed_tab.url) {
        Ok(url) => url,
        Err(error) => {
            restore_closed_tab(&state, closed_tab)?;
            return Err(error);
        }
    };
    match create_tab_internal(
        app,
        state.clone(),
        storage.inner().clone(),
        download_location.inner().clone(),
        adblock.inner().clone(),
        privacy.inner().clone(),
        url,
        closed_tab.title.chars().take(512).collect(),
        group_id,
    )
    .await
    {
        Ok(tab) => Ok(Some(tab)),
        Err(error) => {
            restore_closed_tab(&state, closed_tab)?;
            Err(error)
        }
    }
}

#[tauri::command]
pub async fn create_tab(
    app: AppHandle,
    webview: Webview<Wry>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<TabInfo, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let url = Url::parse("about:blank")
        .map_err(|error| format!("could not construct blank page URL: {error}"))?;
    create_tab_internal(
        app,
        state,
        storage.inner().clone(),
        download_location.inner().clone(),
        adblock.inner().clone(),
        privacy.inner().clone(),
        url,
        "New tab".to_string(),
        None,
    )
    .await
}

async fn create_tab_internal(
    app: AppHandle,
    state: BrowserState,
    storage: StorageService,
    download_location: DownloadLocation,
    adblock: AdblockService,
    privacy: PrivacyService,
    url: Url,
    title: String,
    group_id: Option<String>,
) -> Result<TabInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        create_tab_blocking(
            app,
            state,
            storage,
            download_location,
            adblock,
            privacy,
            url,
            title,
            group_id,
        )
    })
    .await
    .map_err(|error| format!("tab creation worker failed: {error}"))?
}

fn create_tab_blocking(
    app: AppHandle,
    state: BrowserState,
    storage: StorageService,
    download_location: DownloadLocation,
    adblock: AdblockService,
    privacy: PrivacyService,
    url: Url,
    title: String,
    group_id: Option<String>,
) -> Result<TabInfo, String> {
    let (tab_id, previous_active, page_visible) = {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        if group_id
            .as_ref()
            .is_some_and(|group_id| !data.groups.iter().any(|group| &group.id == group_id))
        {
            return Err("tab group no longer exists".to_string());
        }
        let id = data.next_id.max(1);
        data.next_id = id
            .checked_add(1)
            .ok_or_else(|| "tab identifier space is exhausted".to_string())?;
        (
            id.to_string(),
            data.active_tab_id.clone(),
            data.page_visible,
        )
    };
    let tab = TabInfo {
        id: tab_id.clone(),
        title,
        url: url.to_string(),
        group_id,
        sleeping: false,
    };
    let window = app
        .get_window(state.window_label())
        .ok_or_else(|| "browser window is missing".to_string())?;
    let size = window
        .inner_size()
        .map_err(|error| format!("could not read browser window size: {error}"))?;
    let scale = window
        .scale_factor()
        .map_err(|error| format!("could not read browser window scale: {error}"))?;
    let width = f64::from(size.width) / scale;
    let height = f64::from(size.height) / scale;
    let blank_url = Url::parse("about:blank")
        .map_err(|error| format!("could not construct blank page URL: {error}"))?;
    let builder = page_builder(
        app.clone(),
        state.clone(),
        storage,
        download_location,
        tab_id.clone(),
        WebviewUrl::External(blank_url),
    )?;
    let view = window
        .add_child(
            builder,
            tauri::LogicalPosition::new(0.0, 96.0),
            tauri::LogicalSize::new(width, (height - 96.0).max(1.0)),
        )
        .map_err(|error| format!("could not create browser tab: {error}"))?;

    if let Err(error) = attach_tunnel_proxy_auth(&app, &view) {
        if let Err(close_error) = view.close() {
            eprintln!("could not close browser tab after proxy setup failed: {close_error}");
        }
        return Err(error);
    }
    if let Err(error) = view.hide() {
        if let Err(close_error) = view.close() {
            eprintln!("could not close uninitialized browser tab: {close_error}");
        }
        return Err(format!("could not hide new browser tab: {error}"));
    }
    if let Err(error) = adblock::attach_to_webview(&view, adblock, privacy) {
        if let Err(close_error) = view.close() {
            eprintln!("could not close browser tab after interception setup failed: {close_error}");
        }
        return Err(error);
    }
    if let Err(error) = attach_url_history_tracking(app.clone(), &view, state.clone()) {
        if let Err(close_error) = view.close() {
            eprintln!("could not close browser tab after URL tracking setup failed: {close_error}");
        }
        return Err(error);
    }
    if let Err(error) = attach_download_tracking(&app, &view) {
        if let Err(close_error) = view.close() {
            eprintln!(
                "could not close browser tab after download tracking setup failed: {close_error}"
            );
        }
        return Err(error);
    }
    match state.0.lock() {
        Ok(mut data) => {
            if let Some(previous_id) = previous_active.as_ref() {
                data.inactive_since
                    .entry(previous_id.clone())
                    .or_insert_with(Instant::now);
            }
            data.inactive_since.remove(&tab_id);
            data.tabs.push(tab.clone());
            data.active_tab_id = Some(tab_id.clone());
            data.revision = data.revision.saturating_add(1);
        }
        Err(_) => {
            if let Err(close_error) = view.close() {
                eprintln!("could not close browser tab after state update failed: {close_error}");
            }
            return Err("browser tab state lock is poisoned".to_string());
        }
    }
    if url.as_str() != "about:blank" {
        if let Err(error) = view.navigate(url) {
            return Err(rollback_tab_creation(
                &app,
                &state,
                &tab_id,
                previous_active.as_deref(),
                page_visible,
                &view,
                format!("could not navigate new browser tab: {error}"),
            ));
        }
    }
    match previous_active.as_deref() {
        Some(previous_id) => match app.get_webview(&state.page_label(previous_id)) {
            Some(previous) => {
                if let Err(error) = previous.hide() {
                    return Err(rollback_tab_creation(
                        &app,
                        &state,
                        &tab_id,
                        Some(previous_id),
                        page_visible,
                        &view,
                        format!("could not hide previous tab: {error}"),
                    ));
                }
            }
            None => {
                return Err(rollback_tab_creation(
                    &app,
                    &state,
                    &tab_id,
                    Some(previous_id),
                    page_visible,
                    &view,
                    "previous tab webview does not exist".to_string(),
                ));
            }
        },
        None => {}
    }
    if page_visible {
        if let Err(error) = view.show() {
            return Err(rollback_tab_creation(
                &app,
                &state,
                &tab_id,
                previous_active.as_deref(),
                page_visible,
                &view,
                format!("could not show new browser tab: {error}"),
            ));
        }
    }
    queue_session_save(app, state);
    Ok(tab)
}

fn rollback_tab_creation(
    app: &AppHandle,
    state: &BrowserState,
    tab_id: &str,
    previous_active: Option<&str>,
    page_visible: bool,
    view: &tauri::Webview<Wry>,
    error: String,
) -> String {
    let restore_previous = match state.0.lock() {
        Ok(mut data) => rollback_tab_metadata(&mut data, tab_id, previous_active),
        Err(_) => {
            eprintln!("browser tab state lock poisoned while rolling back tab creation");
            false
        }
    };
    if restore_previous {
        if let Some(previous_id) = previous_active {
            if let Some(previous) = app.get_webview(&state.page_label(previous_id)) {
                let restore = if page_visible {
                    previous.show()
                } else {
                    previous.hide()
                };
                if let Err(restore_error) = restore {
                    eprintln!("could not restore previous tab visibility: {restore_error}");
                }
            } else {
                eprintln!("could not restore previous tab because its webview is missing");
            }
        }
    }
    if let Err(close_error) = view.close() {
        eprintln!("could not close browser tab after creation failed: {close_error}");
    }
    error
}

fn rollback_tab_metadata(
    data: &mut BrowserData,
    tab_id: &str,
    previous_active: Option<&str>,
) -> bool {
    let was_active = data.active_tab_id.as_deref() == Some(tab_id);
    data.tabs.retain(|tab| tab.id != tab_id);
    data.inactive_since.remove(tab_id);
    data.navigation_generations.remove(tab_id);
    if was_active {
        data.active_tab_id = previous_active.map(str::to_string);
        if let Some(previous_id) = previous_active {
            data.inactive_since.remove(previous_id);
        }
    }
    data.revision = data.revision.saturating_add(1);
    was_active
}

#[tauri::command]
pub async fn close_tab(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<TabStateSnapshot, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let storage = storage.inner().clone();
    let download_location = download_location.inner().clone();
    let adblock = adblock.inner().clone();
    let privacy = privacy.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        close_tab_for_state(
            &app,
            &tab_id,
            &state,
            &storage,
            &download_location,
            &adblock,
            &privacy,
            true,
        )
    })
    .await
    .map_err(|error| format!("tab closing worker failed: {error}"))?
}

fn close_tab_for_state(
    app: &AppHandle,
    tab_id: &str,
    state: &BrowserState,
    storage: &StorageService,
    download_location: &DownloadLocation,
    adblock: &AdblockService,
    privacy: &PrivacyService,
    should_remember_closed_tab: bool,
) -> Result<TabStateSnapshot, String> {
    validate_tab_id(&tab_id)?;
    let _lifecycle_guard = state
        .1
        .tab_lifecycle_lock
        .lock()
        .map_err(|_| "browser tab lifecycle lock is poisoned".to_string())?;
    let was_sleeping = {
        let data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        data.tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .map(|tab| tab.sleeping)
            .ok_or_else(|| "tab does not exist".to_string())?
    };
    if !was_sleeping {
        let view = app
            .get_webview(&state.page_label(&tab_id))
            .ok_or_else(|| "tab webview does not exist".to_string())?;
        view.close()
            .map_err(|error| format!("could not close tab: {error}"))?;
    }

    let (was_active, next_active, closed_tab) = {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let index = data
            .tabs
            .iter()
            .position(|tab| tab.id == tab_id)
            .ok_or_else(|| "tab does not exist".to_string())?;
        let removed = data.tabs.remove(index);
        data.inactive_since.remove(tab_id);
        data.active_downloads.remove(tab_id);
        data.navigation_generations.remove(tab_id);
        let was_active = data.active_tab_id.as_deref() == Some(&tab_id);
        if was_active {
            let next = data.tabs.get(index.min(data.tabs.len().saturating_sub(1)));
            data.active_tab_id = next.map(|tab| tab.id.clone());
        }
        data.revision = data.revision.saturating_add(1);
        (was_active, data.active_tab_id.clone(), removed)
    };
    if should_remember_closed_tab {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        remember_closed_tab(&mut data, closed_tab);
    }
    if was_active {
        if let Some(next_id) = next_active {
            activate_tab_with_lifecycle_lock(
                app,
                &next_id,
                state,
                storage,
                download_location,
                adblock,
                privacy,
            )?;
        }
    }
    queue_session_save(app.clone(), state.clone());
    tab_state_snapshot_for_state(state)
}

fn remember_closed_tab(data: &mut BrowserData, tab: TabInfo) {
    if data.closed_tabs.len() == MAX_CLOSED_TABS {
        data.closed_tabs.remove(0);
    }
    data.closed_tabs.push(tab);
}

fn update_tab_url(data: &mut BrowserData, tab_id: &str, url: String) -> Result<bool, String> {
    validate_tab_id(tab_id)?;
    if !is_http_url(&url) {
        return Err("page URL must use HTTP or HTTPS".to_string());
    }
    let tab = data
        .tabs
        .iter_mut()
        .find(|tab| tab.id == tab_id)
        .ok_or_else(|| "tab does not exist".to_string())?;
    if tab.url == url {
        return Ok(false);
    }
    tab.url = url;
    data.revision = data.revision.saturating_add(1);
    Ok(true)
}

fn restore_closed_tab(state: &BrowserState, tab: TabInfo) -> Result<(), String> {
    let mut data = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?;
    remember_closed_tab(&mut data, tab);
    Ok(())
}

#[tauri::command]
pub async fn activate_tab(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    download_location: State<'_, DownloadLocation>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<TabStateSnapshot, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let storage = storage.inner().clone();
    let download_location = download_location.inner().clone();
    let adblock = adblock.inner().clone();
    let privacy = privacy.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        activate_tab_internal(
            &app,
            &tab_id,
            &state,
            &storage,
            &download_location,
            &adblock,
            &privacy,
        )?;
        tab_state_snapshot_for_state(&state)
    })
    .await
    .map_err(|error| format!("tab activation worker failed: {error}"))?
}

#[tauri::command]
pub fn reorder_tabs(
    app: AppHandle,
    webview: Webview<Wry>,
    order: Vec<String>,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<TabStateSnapshot, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let mut data = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?;
    if order.len() != data.tabs.len() {
        return Err("tab order must contain every open tab exactly once".to_string());
    }
    let current: std::collections::HashSet<&str> =
        data.tabs.iter().map(|tab| tab.id.as_str()).collect();
    let requested: std::collections::HashSet<&str> = order.iter().map(String::as_str).collect();
    if requested.len() != order.len() || requested != current {
        return Err("tab order contains an unknown or duplicate tab".to_string());
    }
    let mut ordered = Vec::with_capacity(data.tabs.len());
    for id in order {
        let index = data
            .tabs
            .iter()
            .position(|tab| tab.id == id)
            .ok_or_else(|| "tab order contains an unknown tab".to_string())?;
        ordered.push(data.tabs[index].clone());
    }
    data.tabs = ordered;
    data.revision = data.revision.saturating_add(1);
    drop(data);
    let snapshot = tab_state_snapshot_for_state(&state)?;
    queue_session_save(app, state);
    Ok(snapshot)
}

#[tauri::command]
pub async fn navigate(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    input: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<String, String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    adblock::ensure_preferences_loaded(storage.inner(), adblock.inner()).await?;
    privacy::ensure_preferences_loaded(storage.inner(), privacy.inner()).await?;
    privacy::ensure_site_permissions_loaded(storage.inner(), privacy.inner()).await?;
    let view = get_tab_view(&app, &tab_id, &state)?;
    let target = match parse_input(&input)? {
        ParsedInput::Url(url) | ParsedInput::Search(url) => url,
    };
    view.navigate(target.clone())
        .map_err(|error| format!("navigation failed: {error}"))?;
    Ok(target.to_string())
}

#[tauri::command]
pub fn go_back(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let view = get_tab_view(&app, &tab_id, &state)?;
    view.eval("history.back()")
        .map_err(|error| format!("could not navigate backward: {error}"))
}

#[tauri::command]
pub fn go_forward(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let view = get_tab_view(&app, &tab_id, &state)?;
    view.eval("history.forward()")
        .map_err(|error| format!("could not navigate forward: {error}"))
}

#[tauri::command]
pub fn reload(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    get_tab_view(&app, &tab_id, &state)?
        .reload()
        .map_err(|error| format!("reload failed: {error}"))
}

#[tauri::command]
pub fn hard_reload(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    let view = get_tab_view(&app, &tab_id, &state)?;

    #[cfg(windows)]
    {
        use std::sync::mpsc;

        use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
        use windows::core::HSTRING;

        let (sender, receiver) = mpsc::sync_channel(1);
        view.with_webview(move |platform| {
            let callback_sender = sender.clone();
            let dispatch_result = (|| -> Result<(), String> {
                unsafe {
                    let core = platform
                        .controller()
                        .CoreWebView2()
                        .map_err(|error| format!("could not access WebView2: {error}"))?;
                    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                        move |result, _| {
                            let result =
                                result.map_err(|error| format!("hard reload failed: {error}"));
                            if callback_sender.send(result).is_err() {
                                eprintln!("could not receive hard reload result");
                            }
                            Ok(())
                        },
                    ));
                    core.CallDevToolsProtocolMethod(
                        &HSTRING::from("Page.reload"),
                        &HSTRING::from(r#"{"ignoreCache":true}"#),
                        &handler,
                    )
                    .map_err(|error| format!("could not start hard reload: {error}"))
                }
            })();
            if let Err(error) = dispatch_result {
                let _ = sender.send(Err(error));
            }
        })
        .map_err(|error| format!("could not access browser webview: {error}"))?;
        receiver
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| format!("timed out waiting for hard reload: {error}"))??;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = view;
        Err("Hard reload is supported only on Windows WebView2.".to_string())
    }
}

#[tauri::command]
pub fn stop(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    get_tab_view(&app, &tab_id, &state)?
        .eval("window.stop()")
        .map_err(|error| format!("could not stop page loading: {error}"))
}

#[tauri::command]
pub async fn go_home(
    app: AppHandle,
    webview: Webview<Wry>,
    tab_id: String,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
    storage: State<'_, StorageService>,
    adblock: State<'_, AdblockService>,
    privacy: State<'_, PrivacyService>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    adblock::ensure_preferences_loaded(storage.inner(), adblock.inner()).await?;
    privacy::ensure_preferences_loaded(storage.inner(), privacy.inner()).await?;
    privacy::ensure_site_permissions_loaded(storage.inner(), privacy.inner()).await?;
    let view = get_tab_view(&app, &tab_id, &state)?;
    let target = Url::parse("https://www.google.com/")
        .map_err(|error| format!("could not construct home page URL: {error}"))?;
    view.navigate(target)
        .map_err(|error| format!("could not open home page: {error}"))
}

#[tauri::command]
pub fn resize_active_view(
    app: AppHandle,
    webview: Webview<Wry>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    normal_state: State<'_, BrowserState>,
    window_states: State<'_, BrowserWindowStates>,
) -> Result<(), String> {
    let state = state_for_window(
        webview.window().label(),
        normal_state.inner(),
        window_states.inner(),
    )?;
    if ![x, y, width, height].iter().all(|value| value.is_finite())
        || x < 0.0
        || y < 0.0
        || width < 1.0
        || height < 1.0
    {
        return Err("invalid webview bounds".to_string());
    }
    let active_id = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?
        .active_tab_id
        .clone();
    let Some(active_id) = active_id else {
        return Ok(());
    };
    let view = app
        .get_webview(&state.page_label(&active_id))
        .ok_or_else(|| "active tab webview does not exist".to_string())?;
    view.set_bounds(tauri::Rect {
        position: tauri::LogicalPosition::new(x, y).into(),
        size: tauri::LogicalSize::new(width, height).into(),
    })
    .map_err(|error| format!("could not set active tab bounds: {error}"))
}

fn get_tab_view(
    app: &AppHandle,
    tab_id: &str,
    state: &BrowserState,
) -> Result<tauri::Webview<Wry>, String> {
    validate_tab_id(tab_id)?;
    let exists = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?
        .tabs
        .iter()
        .any(|tab| tab.id == tab_id);
    if !exists {
        return Err("tab does not exist".to_string());
    }
    app.get_webview(&state.page_label(tab_id))
        .ok_or_else(|| "tab webview does not exist".to_string())
}

fn get_awake_tab_view(
    app: &AppHandle,
    tab_id: &str,
    state: &BrowserState,
) -> Result<tauri::Webview<Wry>, String> {
    validate_tab_id(tab_id)?;
    let sleeping = state
        .0
        .lock()
        .map_err(|_| "browser tab state lock is poisoned".to_string())?
        .tabs
        .iter()
        .find(|tab| tab.id == tab_id)
        .ok_or_else(|| "tab does not exist".to_string())?
        .sleeping;
    if sleeping {
        return Err("wake the sleeping tab before printing it".to_string());
    }
    get_tab_view(app, tab_id, state)
}

fn validate_pdf_output_path(file_path: &str) -> Result<PathBuf, String> {
    if file_path.is_empty() || file_path.len() > 32_767 {
        return Err("the selected PDF path is invalid".to_string());
    }
    let mut path = PathBuf::from(file_path);
    if !path.is_absolute() {
        return Err("the selected PDF path must be absolute".to_string());
    }
    match path.extension().and_then(|extension| extension.to_str()) {
        None => {
            path.set_extension("pdf");
        }
        Some(extension) if extension.eq_ignore_ascii_case("pdf") => {}
        Some(_) => return Err("the selected file must use the .pdf extension".to_string()),
    }
    if path.file_name().is_none() {
        return Err("the selected PDF path must include a file name".to_string());
    }
    let parent = path
        .parent()
        .ok_or_else(|| "the selected PDF path must include a directory".to_string())?;
    if !parent.is_dir() {
        return Err("the selected PDF directory does not exist".to_string());
    }
    if path.is_dir() {
        return Err("the selected PDF path is a directory".to_string());
    }
    Ok(path)
}

fn validate_tab_id(tab_id: &str) -> Result<(), String> {
    if tab_id.is_empty() || !tab_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("invalid tab identifier".to_string());
    }
    Ok(())
}

fn validate_group_id(group_id: &str) -> Result<(), String> {
    if group_id.is_empty()
        || group_id.len() > 64
        || !group_id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("invalid tab group identifier".to_string());
    }
    Ok(())
}

fn validate_group_details(name: &str, color: &str) -> Result<(String, String), String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err("Tab group names must contain between 1 and 64 characters.".to_string());
    }
    let color = color.to_ascii_lowercase();
    if !TAB_GROUP_COLORS.contains(&color.as_str()) {
        return Err("Choose a supported tab group color.".to_string());
    }
    Ok((name.to_string(), color))
}

fn assign_tab_to_group(
    data: &mut BrowserData,
    tab_id: &str,
    group_id: Option<&str>,
) -> Result<(), String> {
    validate_tab_id(tab_id)?;
    if let Some(group_id) = group_id {
        validate_group_id(group_id)?;
        if !data.groups.iter().any(|group| group.id == group_id) {
            return Err("tab group no longer exists".to_string());
        }
    }
    let tab = data
        .tabs
        .iter_mut()
        .find(|tab| tab.id == tab_id)
        .ok_or_else(|| "tab does not exist".to_string())?;
    tab.group_id = group_id.map(str::to_string);
    data.revision = data.revision.saturating_add(1);
    Ok(())
}

fn activate_tab_internal(
    app: &AppHandle,
    tab_id: &str,
    state: &BrowserState,
    storage: &StorageService,
    download_location: &DownloadLocation,
    adblock_service: &AdblockService,
    privacy_service: &PrivacyService,
) -> Result<(), String> {
    let _lifecycle_guard = state
        .1
        .tab_lifecycle_lock
        .lock()
        .map_err(|_| "browser tab lifecycle lock is poisoned".to_string())?;
    activate_tab_with_lifecycle_lock(
        app,
        tab_id,
        state,
        storage,
        download_location,
        adblock_service,
        privacy_service,
    )
}

fn activate_tab_with_lifecycle_lock(
    app: &AppHandle,
    tab_id: &str,
    state: &BrowserState,
    storage: &StorageService,
    download_location: &DownloadLocation,
    adblock_service: &AdblockService,
    privacy_service: &PrivacyService,
) -> Result<(), String> {
    validate_tab_id(tab_id)?;
    let (should_wake, saved_tab) = {
        let data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let tab = data
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .ok_or_else(|| "tab does not exist".to_string())?;
        (tab.sleeping, tab.clone())
    };
    if should_wake {
        restore_sleeping_tab_webview(
            app,
            state,
            &saved_tab,
            storage.clone(),
            download_location.clone(),
            adblock_service.clone(),
            privacy_service.clone(),
        )?;
    }

    let (previous_id, visible) = {
        let mut data = state
            .0
            .lock()
            .map_err(|_| "browser tab state lock is poisoned".to_string())?;
        let now = Instant::now();
        if let Some(previous_id) = data
            .active_tab_id
            .as_ref()
            .filter(|previous_id| previous_id.as_str() != tab_id)
            .cloned()
        {
            data.inactive_since.entry(previous_id).or_insert(now);
        }
        data.inactive_since.remove(tab_id);
        data.active_downloads.remove(tab_id);
        let tab = data
            .tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id)
            .ok_or_else(|| "tab does not exist".to_string())?;
        tab.sleeping = false;
        let previous = data.active_tab_id.replace(tab_id.to_string());
        data.revision = data.revision.saturating_add(1);
        (previous, data.page_visible)
    };
    if let Some(previous_id) = previous_id.filter(|previous| previous != tab_id) {
        if let Some(previous) = app.get_webview(&state.page_label(&previous_id)) {
            previous
                .hide()
                .map_err(|error| format!("could not hide previous tab: {error}"))?;
        }
    }
    let active = app
        .get_webview(&state.page_label(tab_id))
        .ok_or_else(|| "tab webview does not exist".to_string())?;
    if visible {
        active
            .show()
            .map_err(|error| format!("could not show tab: {error}"))?;
    } else {
        active
            .hide()
            .map_err(|error| format!("could not hide tab: {error}"))?;
    }
    if should_wake {
        let event = TabSleepEvent {
            tab_id: tab_id.to_string(),
            sleeping: false,
        };
        if let Err(error) = app.emit_to(state.window_label(), "browser:tab-sleep", event) {
            eprintln!("could not notify browser chrome about a resumed tab: {error}");
        }
    }
    queue_session_save(app.clone(), state.clone());
    Ok(())
}

fn restore_sleeping_tab_webview(
    app: &AppHandle,
    state: &BrowserState,
    tab: &TabInfo,
    storage: StorageService,
    download_location: DownloadLocation,
    adblock_service: AdblockService,
    privacy_service: PrivacyService,
) -> Result<(), String> {
    let url = safe_session_url(&tab.url)?;
    let window = app
        .get_window(state.window_label())
        .ok_or_else(|| "browser window is missing".to_string())?;
    let size = window
        .inner_size()
        .map_err(|error| format!("could not read browser window size: {error}"))?;
    let scale = window
        .scale_factor()
        .map_err(|error| format!("could not read browser window scale: {error}"))?;
    let blank_url =
        Url::parse("about:blank").map_err(|error| format!("invalid blank URL: {error}"))?;
    let builder = page_builder(
        app.clone(),
        state.clone(),
        storage,
        download_location,
        tab.id.clone(),
        WebviewUrl::External(blank_url),
    )?;
    let view = window
        .add_child(
            builder,
            tauri::LogicalPosition::new(0.0, 96.0),
            tauri::LogicalSize::new(
                f64::from(size.width) / scale,
                (f64::from(size.height) / scale - 96.0).max(1.0),
            ),
        )
        .map_err(|error| format!("could not restore sleeping tab: {error}"))?;
    if let Err(error) = attach_tunnel_proxy_auth(app, &view) {
        if let Err(close_error) = view.close() {
            eprintln!("could not close restored tab after proxy setup failed: {close_error}");
        }
        return Err(error);
    }
    if let Err(error) = view.hide() {
        if let Err(close_error) = view.close() {
            eprintln!("could not close partially restored tab: {close_error}");
        }
        return Err(format!("could not hide restored tab: {error}"));
    }
    if let Err(error) = adblock::attach_to_webview(&view, adblock_service, privacy_service) {
        if let Err(close_error) = view.close() {
            eprintln!(
                "could not close restored tab after interception setup failed: {close_error}"
            );
        }
        return Err(error);
    }
    if let Err(error) = attach_url_history_tracking(app.clone(), &view, state.clone()) {
        if let Err(close_error) = view.close() {
            eprintln!(
                "could not close restored tab after URL tracking setup failed: {close_error}"
            );
        }
        return Err(error);
    }
    if let Err(error) = attach_download_tracking(&app, &view) {
        if let Err(close_error) = view.close() {
            eprintln!(
                "could not close restored tab after download tracking setup failed: {close_error}"
            );
        }
        return Err(error);
    }
    if url.as_str() != "about:blank" {
        if let Err(error) = view.navigate(url) {
            if let Err(close_error) = view.close() {
                eprintln!("could not close restored tab after navigation failed: {close_error}");
            }
            return Err(format!("could not reload sleeping tab: {error}"));
        }
    }
    Ok(())
}

fn queue_session_save(app: AppHandle, state: BrowserState) {
    if !state.persists_session() {
        return;
    }
    if state
        .1
        .session_save_pending
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    state.1.session_save_failed.store(false, Ordering::Release);

    let storage = app.state::<StorageService>().inner().clone();
    let save_state = state.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !save_state.1.session_save_pending.load(Ordering::Acquire) {
            return;
        }
        if let Err(error) = persist_pending_session_save(&save_state, &storage, false).await {
            eprintln!("could not persist browser session: {error}");
        }
    });
}

pub async fn flush_session_on_exit(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<BrowserState>().inner().clone();
    if !state.persists_session() {
        return Ok(());
    }
    let storage = app.state::<StorageService>().inner().clone();
    persist_pending_session_save(&state, &storage, true).await
}

async fn persist_pending_session_save(
    state: &BrowserState,
    storage: &StorageService,
    force: bool,
) -> Result<(), String> {
    let _save_guard = state.1.session_save_lock.lock().await;
    let mut force = force;
    loop {
        if !force
            && !state.1.session_save_pending.load(Ordering::Acquire)
            && !state.1.session_save_failed.load(Ordering::Acquire)
        {
            return Ok(());
        }
        force = false;

        let snapshot = match state.0.lock() {
            Ok(data) => session_snapshot(&data),
            Err(_) => {
                state.1.session_save_pending.store(false, Ordering::Release);
                state.1.session_save_failed.store(true, Ordering::Release);
                return Err("browser tab state lock is poisoned while saving session".to_string());
            }
        };
        let revision = snapshot.revision;
        if let Err(error) = storage
            .with_connection(move |connection| crate::storage::save_session(connection, snapshot))
            .await
        {
            state.1.session_save_pending.store(false, Ordering::Release);
            state.1.session_save_failed.store(true, Ordering::Release);
            return Err(error);
        }

        let data = match state.0.lock() {
            Ok(data) => data,
            Err(_) => {
                state.1.session_save_pending.store(false, Ordering::Release);
                state.1.session_save_failed.store(true, Ordering::Release);
                return Err("browser tab state lock is poisoned after saving session".to_string());
            }
        };
        if data.revision == revision {
            state.1.session_save_pending.store(false, Ordering::Release);
            state.1.session_save_failed.store(false, Ordering::Release);
            return Ok(());
        }
    }
}

fn session_snapshot(data: &BrowserData) -> SessionSnapshot {
    SessionSnapshot {
        revision: data.revision,
        tabs: data
            .tabs
            .iter()
            .enumerate()
            .map(|(position, tab)| SessionTab {
                id: tab.id.clone(),
                title: tab.title.clone(),
                url: tab.url.clone(),
                position,
                active: data.active_tab_id.as_deref() == Some(&tab.id),
                group_id: tab.group_id.clone(),
            })
            .collect(),
        groups: data
            .groups
            .iter()
            .map(|group| SessionGroup {
                id: group.id.clone(),
                name: group.name.clone(),
                color: group.color.clone(),
            })
            .collect(),
    }
}

fn safe_session_url(value: &str) -> Result<Url, String> {
    if value == "about:blank" {
        return Url::parse(value).map_err(|error| format!("invalid saved blank URL: {error}"));
    }
    let url = Url::parse(value).map_err(|_| "saved tab URL is invalid".to_string())?;
    if !is_http_url(url.as_str()) {
        return Err("saved tab URL is not an HTTP(S) URL".to_string());
    }
    Ok(url)
}

fn restored_tab_id(restored_tabs: &[(usize, String)], active_position: usize) -> Option<String> {
    restored_tabs
        .iter()
        .find(|(position, _)| *position == active_position)
        .or_else(|| restored_tabs.first())
        .map(|(_, tab_id)| tab_id.clone())
}

fn is_http_url(value: &str) -> bool {
    Url::parse(value)
        .map(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        .unwrap_or(false)
}

fn download_destination(
    location: &DownloadLocation,
    suggested_path: &Path,
) -> Result<PathBuf, String> {
    let directory = location.current()?;
    if !directory.is_absolute() {
        return Err("download directory must be an absolute path".to_string());
    }
    let name = suggested_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    let safe_name = name
        .chars()
        .map(|character| {
            if character.is_control() || "<>:\"/\\|?*".contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect::<String>()
        .trim_matches([' ', '.'])
        .to_string();
    let safe_name = if safe_name.is_empty() {
        "download".to_string()
    } else {
        safe_name
    };
    let candidate = directory.join(&safe_name);
    if !candidate.exists() {
        return Ok(candidate);
    }
    let path = Path::new(&safe_name);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("download");
    let extension = path.extension().and_then(|extension| extension.to_str());
    for suffix in 1..=10_000 {
        let name = match extension {
            Some(extension) => format!("{stem} ({suffix}).{extension}"),
            None => format!("{stem} ({suffix})"),
        };
        let candidate = directory.join(name);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err("could not choose a unique download filename".to_string())
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or_default()
}

fn emit_download_changed(app: &AppHandle) {
    if let Err(error) = app.emit("browser:downloads-updated", ()) {
        eprintln!("could not notify browser windows of download change: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        assign_tab_to_group, idle_tabs_past_timeout, is_page_webview_label,
        parse_tab_sleep_timeout, persist_pending_session_save, prune_tab_runtime_maps,
        remember_closed_tab, remove_cancelled_download_file, restored_tab_id,
        rollback_tab_metadata, safe_session_url, update_tab_url, validate_find_query,
        validate_group_details, validate_pdf_output_path, validate_tab_sleep_timeout, BrowserData,
        BrowserState, TabGroup, TabInfo, TabSleepPolicy, MAX_CLOSED_TABS,
    };
    use std::{
        collections::{HashMap, HashSet},
        time::{Duration, Instant},
    };

    fn tab(id: &str) -> TabInfo {
        TabInfo {
            id: id.to_string(),
            title: format!("Tab {id}"),
            url: "about:blank".to_string(),
            group_id: None,
            sleeping: false,
        }
    }

    #[test]
    fn restored_session_rejects_unsafe_saved_tab_urls() {
        assert!(safe_session_url("javascript:alert(1)").is_err());
        assert!(safe_session_url("ftp://example.com/file").is_err());
        assert!(safe_session_url("not a url").is_err());
        assert_eq!(
            safe_session_url("https://example.com/")
                .expect("HTTPS URL")
                .as_str(),
            "https://example.com/"
        );
        assert_eq!(
            safe_session_url("about:blank").expect("blank URL").as_str(),
            "about:blank"
        );
    }

    #[test]
    fn restored_tab_selection_falls_back_after_skipped_tabs() {
        let restored = vec![(0, "1".to_string()), (2, "3".to_string())];

        assert_eq!(restored_tab_id(&restored, 1), Some("1".to_string()));
        assert_eq!(restored_tab_id(&restored, 2), Some("3".to_string()));
        assert_eq!(restored_tab_id(&[], 0), None);
    }

    #[test]
    fn forced_session_flush_persists_snapshot_without_a_pending_debounce() {
        let directory = tempfile::tempdir().expect("create temporary profile");
        let storage = crate::storage::StorageService::new(directory.path().join("browser.sqlite3"));
        let state = BrowserState::default();
        {
            let mut data = state.0.lock().expect("lock browser state");
            let mut current_tab = tab("1");
            current_tab.url = "https://example.test/".to_string();
            data.tabs = vec![current_tab];
            data.active_tab_id = Some("1".to_string());
            data.revision = 1;
        }

        tauri::async_runtime::block_on(async {
            persist_pending_session_save(&state, &storage, true)
                .await
                .expect("flush session snapshot");
            let snapshot = storage
                .with_connection(crate::storage::load_session)
                .await
                .expect("load flushed session");
            assert_eq!(snapshot.tabs.len(), 1);
            assert_eq!(snapshot.tabs[0].url, "https://example.test/");
            assert!(snapshot.tabs[0].active);
        });
        assert!(!state
            .1
            .session_save_pending
            .load(std::sync::atomic::Ordering::Acquire));
        assert!(!state
            .1
            .session_save_failed
            .load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn canceled_download_cleanup_removes_the_partial_file() {
        let path = std::env::temp_dir().join(format!(
            "eefi-canceled-download-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"partial download").unwrap();

        remove_cancelled_download_file(&path).unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn failed_tab_creation_restores_previous_active_tab() {
        let mut data = BrowserData {
            tabs: vec![tab("1"), tab("2")],
            closed_tabs: Vec::new(),
            inactive_since: HashMap::new(),
            active_downloads: HashSet::new(),
            groups: Vec::new(),
            active_tab_id: Some("2".to_string()),
            next_id: 3,
            next_group_id: 1,
            revision: 2,
            page_visible: true,
            restore_attempted: false,
            navigation_generations: std::collections::HashMap::from([
                ("1".to_string(), 3),
                ("2".to_string(), 7),
            ]),
        };

        assert!(rollback_tab_metadata(&mut data, "2", Some("1")));

        assert_eq!(
            data.tabs
                .iter()
                .map(|tab| tab.id.as_str())
                .collect::<Vec<_>>(),
            ["1"]
        );
        assert_eq!(data.active_tab_id.as_deref(), Some("1"));
        assert_eq!(
            data.navigation_generations.get("1"),
            Some(&3),
            "remaining tabs retain their navigation generation"
        );
        assert!(
            !data.navigation_generations.contains_key("2"),
            "closed tabs lose their navigation generation"
        );
    }

    #[test]
    fn pruning_runtime_maps_retains_only_open_tab_generations_and_hosts() {
        let state = BrowserState::default();
        state
            .initialize(tab("1"), Vec::new())
            .expect("initialize browser state");
        {
            let mut data = state.0.lock().expect("lock browser state");
            data.tabs[0].url = "https://open.example/".to_string();
            data.navigation_generations.insert("1".to_string(), 5);
            data.navigation_generations.insert("closed".to_string(), 3);
        }

        let active_hosts = prune_tab_runtime_maps(&state).expect("prune closed tab runtime state");

        assert_eq!(active_hosts, HashSet::from(["open.example".to_string()]));
        let data = state.0.lock().expect("lock browser state");
        assert_eq!(data.navigation_generations.get("1"), Some(&5));
        assert!(!data.navigation_generations.contains_key("closed"));
    }

    #[test]
    fn find_query_accepts_empty_and_bounded_text() {
        assert!(validate_find_query("").is_ok());
        assert!(validate_find_query(&"a".repeat(512)).is_ok());
        assert!(validate_find_query(&"a".repeat(513)).is_err());
        assert!(validate_find_query(&"é".repeat(257)).is_err());
    }

    #[test]
    fn pdf_output_path_requires_a_pdf_file_in_an_existing_directory() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let path_without_extension = directory.path().join("web page");
        let path = validate_pdf_output_path(&path_without_extension.to_string_lossy())
            .expect("append PDF extension");
        assert_eq!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("pdf")
        );

        let wrong_extension = directory.path().join("web page.txt");
        assert!(validate_pdf_output_path(&wrong_extension.to_string_lossy()).is_err());
        assert!(validate_pdf_output_path("relative.pdf").is_err());
    }

    #[test]
    fn failed_tab_creation_does_not_override_a_newer_active_tab() {
        let mut data = BrowserData {
            tabs: vec![tab("1"), tab("2"), tab("3")],
            closed_tabs: Vec::new(),
            inactive_since: HashMap::new(),
            active_downloads: HashSet::new(),
            groups: Vec::new(),
            active_tab_id: Some("3".to_string()),
            next_id: 4,
            next_group_id: 1,
            revision: 3,
            page_visible: true,
            restore_attempted: false,
            navigation_generations: std::collections::HashMap::new(),
        };

        assert!(!rollback_tab_metadata(&mut data, "2", Some("1")));

        assert_eq!(
            data.tabs
                .iter()
                .map(|tab| tab.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "3"]
        );
        assert_eq!(data.active_tab_id.as_deref(), Some("3"));
    }

    #[test]
    fn tab_groups_assign_and_remove_tabs_with_validation() {
        let mut data = BrowserData {
            tabs: vec![tab("1"), tab("2")],
            closed_tabs: Vec::new(),
            inactive_since: HashMap::new(),
            active_downloads: HashSet::new(),
            groups: vec![TabGroup {
                id: "1".into(),
                name: "Research".into(),
                color: "#4f7ff0".into(),
            }],
            active_tab_id: Some("1".into()),
            next_id: 3,
            next_group_id: 2,
            revision: 1,
            page_visible: true,
            restore_attempted: false,
            navigation_generations: std::collections::HashMap::new(),
        };

        assign_tab_to_group(&mut data, "2", Some("1")).expect("assign tab");
        assert_eq!(data.tabs[1].group_id.as_deref(), Some("1"));
        assign_tab_to_group(&mut data, "2", None).expect("remove tab from group");
        assert_eq!(data.tabs[1].group_id, None);
        assert!(assign_tab_to_group(&mut data, "2", Some("9")).is_err());
        assert!(assign_tab_to_group(&mut data, "9", None).is_err());
    }

    #[test]
    fn tab_group_name_and_color_are_validated() {
        assert_eq!(
            validate_group_details("  Research  ", "#4F7FF0").expect("valid group details"),
            ("Research".to_string(), "#4f7ff0".to_string())
        );
        assert!(validate_group_details("   ", "#4f7ff0").is_err());
        assert!(validate_group_details("Research", "red; background:url(x)").is_err());
    }

    #[test]
    fn tab_sleep_timeout_accepts_only_supported_durations() {
        assert_eq!(parse_tab_sleep_timeout(None).expect("default timeout"), 900);
        assert_eq!(
            parse_tab_sleep_timeout(Some("60".to_string())).expect("one minute timeout"),
            60
        );
        assert!(parse_tab_sleep_timeout(Some("61".to_string())).is_err());
        assert!(parse_tab_sleep_timeout(Some("invalid".to_string())).is_err());
        assert!(validate_tab_sleep_timeout(0).is_ok());
        assert!(validate_tab_sleep_timeout(3600).is_ok());
    }

    #[test]
    fn late_startup_preference_does_not_override_a_user_change() {
        let policy = TabSleepPolicy::default();
        policy.set_timeout_seconds(300);
        policy.initialize_timeout_seconds(60);

        assert_eq!(policy.timeout_seconds(), 300);
    }

    #[test]
    fn idle_sleep_selection_excludes_active_and_recent_tabs() {
        let now = Instant::now();
        let mut data = BrowserData {
            tabs: vec![tab("1"), tab("2"), tab("3"), tab("4"), tab("5")],
            closed_tabs: Vec::new(),
            inactive_since: HashMap::from([
                ("1".to_string(), now - Duration::from_secs(120)),
                ("2".to_string(), now - Duration::from_secs(120)),
                ("3".to_string(), now - Duration::from_secs(30)),
                ("4".to_string(), now - Duration::from_secs(120)),
                ("5".to_string(), now - Duration::from_secs(120)),
            ]),
            active_downloads: HashSet::from(["5".to_string()]),
            groups: Vec::new(),
            active_tab_id: Some("1".to_string()),
            next_id: 6,
            next_group_id: 1,
            revision: 1,
            page_visible: true,
            restore_attempted: false,
            navigation_generations: HashMap::new(),
        };
        data.tabs[3].sleeping = true;

        assert_eq!(
            idle_tabs_past_timeout(&data, now, Duration::from_secs(60)),
            vec!["2".to_string()]
        );
    }

    #[test]
    fn private_window_tabs_are_isolated_from_normal_window_state() {
        let normal = BrowserState::default();
        let private = BrowserState::for_window("private-1".to_string(), true);
        normal
            .initialize(tab("1"), Vec::new())
            .expect("initialize normal tabs");
        private
            .initialize(tab("1"), Vec::new())
            .expect("initialize private tabs");
        private.0.lock().expect("lock private state").tabs[0].title = "Private page".to_string();

        assert_ne!(normal.page_label("1"), private.page_label("1"));
        assert!(!normal.is_private());
        assert!(private.is_private());
        assert_eq!(
            normal.0.lock().expect("lock normal state").tabs[0].title,
            "Tab 1"
        );
        assert_eq!(
            private.0.lock().expect("lock private state").tabs[0].title,
            "Private page"
        );
    }

    #[test]
    fn recently_closed_tabs_are_reopened_in_reverse_close_order_and_bounded() {
        let mut data = BrowserData::default();
        remember_closed_tab(&mut data, tab("1"));
        remember_closed_tab(&mut data, tab("2"));

        assert_eq!(
            data.closed_tabs.pop().expect("most recent closed tab").id,
            "2"
        );
        assert_eq!(data.closed_tabs.pop().expect("older closed tab").id, "1");

        for id in 0..=MAX_CLOSED_TABS {
            remember_closed_tab(&mut data, tab(&id.to_string()));
        }
        assert_eq!(data.closed_tabs.len(), MAX_CLOSED_TABS);
        assert_eq!(
            data.closed_tabs.first().map(|tab| tab.id.as_str()),
            Some("1")
        );
        assert_eq!(
            data.closed_tabs.last().map(|tab| tab.id.as_str()),
            Some("10")
        );
    }

    #[test]
    fn tab_url_updates_preserve_full_paths_and_query_parameters() {
        let mut data = BrowserData::default();
        data.tabs.push(tab("1"));
        let video_url = "https://www.youtube.com/watch?v=video123&list=playlist456".to_string();

        assert!(update_tab_url(&mut data, "1", video_url.clone()).expect("update URL"));
        assert_eq!(data.tabs[0].url, video_url);
        assert!(!update_tab_url(&mut data, "1", video_url).expect("unchanged URL"));
        assert!(update_tab_url(&mut data, "1", "javascript:alert(1)".to_string()).is_err());
    }

    #[test]
    fn recently_closed_tab_keeps_its_latest_route() {
        let mut data = BrowserData::default();
        data.tabs.push(tab("1"));
        let video_url = "https://www.youtube.com/watch?v=video123&list=playlist456";
        update_tab_url(&mut data, "1", video_url.to_string()).expect("update current route");
        let closed_tab = data.tabs.remove(0);

        remember_closed_tab(&mut data, closed_tab);

        assert_eq!(
            data.closed_tabs.last().map(|tab| tab.url.as_str()),
            Some(video_url)
        );
    }

    #[test]
    fn private_window_closed_tabs_remain_in_their_window_state() {
        let normal = BrowserState::default();
        let private = BrowserState::for_window("private-1".to_string(), true);
        remember_closed_tab(
            &mut private.0.lock().expect("lock private state"),
            tab("private"),
        );

        assert!(normal
            .0
            .lock()
            .expect("lock normal state")
            .closed_tabs
            .is_empty());
        assert_eq!(
            private.0.lock().expect("lock private state").closed_tabs[0].id,
            "private"
        );
    }

    #[test]
    fn secondary_normal_windows_have_isolated_nonpersistent_state() {
        let main = BrowserState::default();
        let secondary = BrowserState::for_window("window-2".to_string(), false);
        main.initialize(tab("1"), Vec::new())
            .expect("initialize main window");
        secondary
            .initialize(tab("1"), Vec::new())
            .expect("initialize secondary window");
        let windows = super::BrowserWindowStates::default();
        windows
            .insert("window-2".to_string(), secondary.clone())
            .expect("register secondary window");

        assert!(!secondary.is_private());
        assert!(!secondary.persists_session());
        assert!(main.persists_session());
        assert_eq!(
            super::state_for_window("window-2", &main, &windows)
                .expect("resolve secondary window")
                .window_label(),
            "window-2"
        );
        assert!(super::state_for_window("window-3", &main, &windows).is_err());
    }

    #[test]
    fn devtools_shortcut_is_scoped_to_page_webviews() {
        assert!(is_page_webview_label("page-3"));
        assert!(is_page_webview_label("page-private-2-3"));
        assert!(is_page_webview_label("page-window-4-2"));
        assert!(!is_page_webview_label("main"));
        assert!(!is_page_webview_label("page-private-other-3"));
    }
}
