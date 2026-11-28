// Smart Clipboard recorder + Screen Awareness (Windows port of native/assist):
// a background poller records new clipboard payloads (text/link/files/image via
// the pocket capture helpers) into a local JSON archive with day/count
// retention and per-app exclusions, and the assistTools bridge answers the
// AssistSettings page. Screen awareness adds the DXGI capture → native Q&A
// panel → /api/selection streaming flow (assist::panel + assist::screen); the
// clipboard history panel and its shortcuts remain later milestones and reject
// with an honest note instead of pretending.
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::pocket::clipboard;
use crate::worker::WorkerLog;
use crate::UserEvent;

pub mod panel;
pub mod screen;

const POLL_INTERVAL: Duration = Duration::from_millis(350);
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);
const TEXT_LIMIT: usize = 512 * 1024;
const IMAGE_LIMIT: usize = 4 * 1024 * 1024;
const FILE_COUNT_LIMIT: usize = 128;
const ARCHIVE_LIMIT: usize = 64 * 1024 * 1024;
const VALID_DAYS: [u64; 5] = [1, 7, 30, 90, 365];
const VALID_LIMITS: [u64; 4] = [50, 100, 300, 1000];
/// Password managers are never recorded (AssistPrivacy.defaults parity,
/// matched on the Windows executable name).
const DEFAULT_EXCLUDED: [&str; 3] = ["1password.exe", "bitwarden.exe", "keepassxc.exe"];
/// The panel/shortcut milestones follow this one; the settings page sees the
/// note instead of a dead button.
const PANEL_NOTE: &str = "历史面板将在后续版本提供；当前版本已开始记录并保留剪贴板历史。";
const SHORTCUT_NOTE: &str = "快捷键将在历史面板发布时开放设置。";

/// Bumped whenever the region overlay opens or closes; the Esc watcher exits
/// when the epoch it saw no longer matches.
static REGION_EPOCH: AtomicU64 = AtomicU64::new(0);

const REGION_BLOCKED: &str = "这个应用或区域已排除。";
const NOT_ENABLED: &str = "请先启用此功能。";
const NOT_CONFIGURED: &str = "请先完成模型设置。";
/// Windows has no local OCR: without image input confirmed there is nothing
/// to ask about (the same degradation note the smart selection uses).
const NO_IMAGE_NOTE: &str = "本机暂无文字识别：请在“模型与 API”开启“发送选区图片”，或选择支持图片的模型。";
const SERVER_NOT_READY: &str = "服务尚未就绪，请稍后重试。";
const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub enum Op {
    Ipc { id: i64, values: Value },
    /// The node server announced its URL/token (UserEvent::Ready).
    ServerReady { base: String, token: String },
    /// Async /api/selection status refresh (preferences + key presence).
    ServerStatus { preferences: Value, has_key: bool, issue: String },
    // Screen session (panel / overlay / capture / stream threads → worker).
    OverlayCaptured { rect: (i32, i32, i32, i32) },
    RegionCancelled,
    PanelAsk { text: String },
    PanelQuick { kind: usize },
    PanelCopy,
    PanelClose,
    PanelWindowList,
    PanelBack,
    PanelWindowSelected { index: usize },
    PanelRegion,
    Captured { token: u64, png: Vec<u8>, scope: String, masked: bool },
    CaptureFailed { token: u64, message: String },
    StreamDelta { generation: u64, text: String },
    StreamDone { generation: u64, ok: bool, text: String },
}

#[derive(Clone)]
pub struct AssistHandle {
    sender: Sender<Op>,
}

impl AssistHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
    }

    pub fn sender(&self) -> Sender<Op> {
        self.sender.clone()
    }
}

/// Settings shared between the bridge worker (writer) and the poller (reader).
#[derive(Clone)]
pub struct AssistSettings {
    pub history_enabled: bool,
    pub screen_enabled: bool,
    pub days: u64,
    pub limit: u64,
    pub excluded: Vec<String>,
}

impl Default for AssistSettings {
    fn default() -> Self {
        AssistSettings {
            history_enabled: false,
            screen_enabled: false,
            days: 30,
            limit: 300,
            excluded: DEFAULT_EXCLUDED.iter().map(|name| name.to_string()).collect(),
        }
    }
}

impl AssistSettings {
    fn excluded_allows(&self, app: &str) -> bool {
        let lower = app.to_lowercase();
        !self.excluded.iter().any(|entry| lower == *entry || lower.starts_with(&format!("{entry}.")))
    }

    fn validate(&self) -> Result<(), String> {
        if !VALID_DAYS.contains(&self.days) || !VALID_LIMITS.contains(&self.limit) {
            return Err("历史保留设置无效。".into());
        }
        if self.excluded.len() > 64 || self.excluded.iter().any(|entry| entry.is_empty() || entry.len() > 260) {
            return Err("排除的应用列表无效。".into());
        }
        Ok(())
    }
}

/// One archived payload. Images keep base64 PNG bytes; file entries keep the
/// path list (pocket four-format parity: text/link/richText folded to text,
/// files, image).
#[derive(Clone)]
struct Entry {
    id: String,
    kind: String,
    text: String,
    app: String,
    at: u64,
    pinned: bool,
    files: Vec<String>,
    image_base64: Option<String>,
}

impl Entry {
    fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "kind": self.kind,
            "text": self.text,
            "app": self.app,
            "at": self.at,
            "pinned": self.pinned,
        });
        if !self.files.is_empty() {
            value["files"] = json!(self.files);
        }
        if let Some(image) = &self.image_base64 {
            value["image"] = json!(image);
        }
        value
    }
}

pub struct AssistCore {
    root: PathBuf,
    settings: AssistSettings,
    entries: Vec<Entry>,
    load_issue: String,
}

impl AssistCore {
    fn open(data_dir: &Path) -> AssistCore {
        let root = data_dir.join("assist");
        let _ = std::fs::create_dir_all(&root);
        let mut settings = AssistSettings::default();
        if let Ok(text) = std::fs::read_to_string(root.join("settings.json")) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                settings.history_enabled = value.get("historyEnabled").and_then(Value::as_bool).unwrap_or(false);
                settings.screen_enabled = value.get("screenEnabled").and_then(Value::as_bool).unwrap_or(false);
                settings.days = value.get("days").and_then(Value::as_u64).unwrap_or(30);
                settings.limit = value.get("limit").and_then(Value::as_u64).unwrap_or(300);
                settings.excluded = value
                    .get("excluded")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_else(|| AssistSettings::default().excluded);
                // Settings from before a format change keep the defaults.
                if settings.validate().is_err() {
                    settings = AssistSettings::default();
                }
            }
        }
        let mut load_issue = String::new();
        let entries = match std::fs::read_to_string(root.join("clipboard-history.json")) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(value) => value
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(|item| entry_from_json(item)).collect())
                    .unwrap_or_default(),
                Err(_) => {
                    load_issue = "无法读取剪贴板历史，请先检查存储文件。".into();
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        AssistCore { root, settings, entries, load_issue }
    }

    fn save_settings(&self) -> Result<(), String> {
        self.settings.validate()?;
        let body = json!({
            "historyEnabled": self.settings.history_enabled,
            "screenEnabled": self.settings.screen_enabled,
            "days": self.settings.days,
            "limit": self.settings.limit,
            "excluded": self.settings.excluded,
        });
        write_atomic(&self.root.join("settings.json"), &serde_json::to_vec_pretty(&body).unwrap_or_default())
    }

    fn save_entries(&self) -> Result<(), String> {
        let body = json!({"version": 1, "entries": self.entries.iter().map(Entry::to_json).collect::<Vec<_>>()});
        let bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        if bytes.len() > ARCHIVE_LIMIT {
            return Err("剪贴板历史超出本地上限，已停止记录。".into());
        }
        write_atomic(&self.root.join("clipboard-history.json"), &bytes)
    }

    /// Drops unpinned entries past the day/count bounds; pinned entries never
    /// count toward the cap (they stay until deleted, per the settings copy).
    fn prune(&mut self) {
        let cutoff = now_unix().saturating_sub(self.settings.days * 86_400);
        self.entries.retain(|entry| entry.pinned || entry.at >= cutoff);
        let limit = self.settings.limit as usize;
        loop {
            let Some(oldest) = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| !entry.pinned)
                .min_by_key(|(_, entry)| entry.at)
                .map(|(index, _)| index)
            else {
                break;
            };
            if self.entries.iter().filter(|entry| !entry.pinned).count() <= limit {
                break;
            }
            self.entries.remove(oldest);
        }
    }

    fn add(&mut self, entry: Entry) -> Result<(), String> {
        self.entries.push(entry);
        self.prune();
        self.save_entries()
    }

    fn status(&self, feature: &str) -> Value {
        let enabled = match feature {
            "screen-awareness" => self.settings.screen_enabled,
            _ => self.settings.history_enabled,
        };
        // Win shows exe names in the picker's absence; appNames mirrors them.
        let mut app_names = BTreeMap::new();
        for entry in &self.settings.excluded {
            app_names.insert(entry.clone(), entry.trim_end_matches(".exe").to_string());
        }
        json!({
            "enabled": enabled,
            "shortcuts": {
                "history": {"shortcutLabel": "", "shortcutReady": false, "shortcutIssue": SHORTCUT_NOTE},
                "screen": {"shortcutLabel": "", "shortcutReady": false, "shortcutIssue": SHORTCUT_NOTE},
            },
            "excluded": self.settings.excluded,
            "appNames": app_names,
            "days": self.settings.days,
            "limit": self.settings.limit,
            "screenPermission": true,
            "accessibility": true,
            "issue": self.load_issue,
        })
    }
}

fn entry_from_json(item: &Value) -> Option<Entry> {
    Some(Entry {
        id: item.get("id").and_then(Value::as_str)?.to_owned(),
        kind: item.get("kind").and_then(Value::as_str)?.to_owned(),
        text: item.get("text").and_then(Value::as_str).unwrap_or_default().to_owned(),
        app: item.get("app").and_then(Value::as_str).unwrap_or_default().to_owned(),
        at: item.get("at").and_then(Value::as_u64)?,
        pinned: item.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        files: item
            .get("files")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default(),
        image_base64: item.get("image").and_then(Value::as_str).map(str::to_owned),
    })
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let temporary = target.with_extension("tmp");
    std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
    if target.exists() {
        let _ = std::fs::remove_file(target);
    }
    std::fs::rename(&temporary, target).map_err(|e| e.to_string())
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|value| value.as_secs()).unwrap_or(0)
}

fn write_error(error: String) -> (bool, Option<String>, Option<String>) {
    (false, None, Some(error))
}

/// One poller tick: a changed sequence number and an allowed foreground app
/// produce a new archive entry (AssistTools.pollClipboard parity).
fn poll_once(core: &Arc<Mutex<AssistCore>>, shared: &Arc<AssistShared>, last_change: &mut u32, log: &Arc<WorkerLog>) {
    let enabled = {
        let guard = core.lock().unwrap();
        guard.settings.history_enabled && guard.load_issue.is_empty()
    };
    if !enabled {
        // Keep the baseline fresh so enabling doesn't replay old payloads.
        *last_change = clipboard::sequence_number();
        return;
    }
    let next = clipboard::sequence_number();
    if next == *last_change {
        return;
    }
    let app = foreground_app().unwrap_or_default();
    let settings_excluded_ok = core.lock().unwrap().settings.excluded_allows(&app);
    let capture = (!app.is_empty() && settings_excluded_ok).then(clipboard::capture);
    *last_change = next;
    let Some(capture) = capture else { return };
    let Some(capture) = capture.ok() else { return };
    let entry = match build_entry(&capture, &app) {
        Some(entry) => entry,
        None => return,
    };
    let mut guard = core.lock().unwrap();
    match guard.add(entry) {
        Ok(()) => {
            shared.revision.fetch_add(1, Ordering::Relaxed);
        }
        Err(error) => {
            log.append(format!("[assist] archive write failed: {error}\n").as_bytes());
            guard.load_issue = error;
        }
    }
    let _ = prune_periodic(&mut guard);
}

fn prune_periodic(core: &mut AssistCore) -> Result<(), String> {
    core.prune();
    core.save_entries()
}

fn build_entry(capture: &clipboard::Captured, app: &str) -> Option<Entry> {
    let id = crate::pocket::store::uuid_v4();
    let kind = capture.kind.to_string();
    let (text, files, image_base64) = match kind.as_str() {
        "files" => {
            let files = capture.files.as_ref()?;
            if files.is_empty() || files.len() > FILE_COUNT_LIMIT {
                return None;
            }
            let names = files.iter().map(|path| path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()).collect::<Vec<_>>().join("\n");
            (
                names,
                files.iter().map(|path| path.to_string_lossy().to_string()).collect(),
                None,
            )
        }
        "image" => {
            let png = capture.image_png.as_ref()?;
            if png.len() > IMAGE_LIMIT {
                return None;
            }
            (String::new(), Vec::new(), Some(base64_encode(png)))
        }
        "richText" => {
            // Only the plain text is archived on Windows (the Mac RTF
            // re-issue has no Windows writer).
            let text = capture.text.clone().unwrap_or_default();
            if text.is_empty() || text.len() > TEXT_LIMIT {
                return None;
            }
            (text, Vec::new(), None)
        }
        _ => {
            let text = capture.text.clone()?;
            if text.is_empty() || text.len() > TEXT_LIMIT {
                return None;
            }
            (text, Vec::new(), None)
        }
    };
    Some(Entry { id, kind, text, app: app.to_string(), at: now_unix(), pinned: false, files, image_base64 })
}

fn foreground_app() -> Option<String> {
    // The foreground window's executable base name stands in for the macOS
    // bundle identifier (shared query helper with the window enumeration).
    let hwnd = clipboard::foreground_window();
    if hwnd == 0 {
        return None;
    }
    let mut process_id: u32 = 0;
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd as windows_sys::Win32::Foundation::HWND, &mut process_id);
    }
    if process_id == 0 {
        return None;
    }
    screen::process_exe_name(process_id)
}

/// Minimal base64 (RFC 4648) for archived images.
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let triple = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        encoded.push(TABLE[(triple >> 18) as usize & 63] as char);
        encoded.push(TABLE[(triple >> 12) as usize & 63] as char);
        encoded.push(if chunk.len() > 1 { TABLE[(triple >> 6) as usize & 63] as char } else { '=' });
        encoded.push(if chunk.len() > 2 { TABLE[triple as usize & 63] as char } else { '=' });
    }
    encoded
}

/// Poller/worker rendezvous: the revision counter bumps on every new entry so
/// a future panel can invalidate its list cheaply.
pub struct AssistShared {
    pub revision: AtomicU64,
}

impl AssistShared {
    fn new() -> AssistShared {
        AssistShared { revision: AtomicU64::new(0) }
    }
}

pub fn spawn(data_dir: &Path, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) -> AssistHandle {
    let core = Arc::new(Mutex::new(AssistCore::open(data_dir)));
    let shared = Arc::new(AssistShared::new());
    let (sender, receiver) = channel::<Op>();
    // Poller thread: records while the history feature is enabled.
    {
        let core = core.clone();
        let shared = shared.clone();
        let log = log.clone();
        std::thread::Builder::new()
            .name("assist-poller".into())
            .spawn(move || {
                let mut last_change = clipboard::sequence_number();
                let mut last_prune = std::time::Instant::now();
                loop {
                    std::thread::sleep(POLL_INTERVAL);
                    poll_once(&core, &shared, &mut last_change, &log);
                    if last_prune.elapsed() >= PRUNE_INTERVAL {
                        last_prune = std::time::Instant::now();
                        if let Ok(mut guard) = core.lock() {
                            if guard.settings.history_enabled {
                                let _ = prune_periodic(&mut *guard);
                            }
                        }
                    }
                }
            })
            .expect("assist poller thread");
    }
    let worker_sender = sender.clone();
    std::thread::Builder::new()
        .name("assist-worker".into())
        .spawn(move || worker_loop(core, worker_sender, receiver, proxy, log))
        .expect("assist worker thread");
    AssistHandle { sender }
}

// ---------------------------------------------------------------------------
// Screen Awareness session (worker-local state; every mutation flows through
// the Op channel, so no extra locking is needed)

#[derive(Default)]
struct ScreenState {
    server: Option<(String, String)>,
    preferences: Value,
    has_key: bool,
    server_issue: String,
    english: bool,
    session: Option<ScreenSession>,
    /// Last enumerated picker list (rects included, for capture on pick).
    windows: Vec<screen::WindowEntry>,
    overlay_active: bool,
    next_token: u64,
}

struct ScreenSession {
    token: u64,
    scope: String,
    png_base64: Option<String>,
    result: String,
    history: Vec<(String, String)>,
    pending_question: String,
    working: bool,
    generation: u64,
    position: (i32, i32),
}

impl ScreenState {
    fn next_token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    fn model(&self) -> String {
        self.preferences
            .get("configuration")
            .and_then(|c| c.get("model"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn image_input_confirmed(&self) -> bool {
        self.preferences
            .get("configuration")
            .and_then(|c| c.get("imageInputConfirmed"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn translation_language(&self) -> String {
        self.preferences
            .get("configuration")
            .and_then(|c| c.get("translationLanguage"))
            .and_then(Value::as_str)
            .unwrap_or("zh-CN")
            .to_string()
    }

    fn configured(&self) -> bool {
        self.has_key && !self.model().is_empty() && self.server_issue.is_empty()
    }
}

/// Screen settings snapshot (the clipboard recorder's core owns the file).
fn screen_settings(core: &Arc<Mutex<AssistCore>>) -> (bool, Vec<String>) {
    match core.lock() {
        Ok(guard) => (guard.settings.screen_enabled, guard.settings.excluded.clone()),
        Err(_) => (false, Vec::new()),
    }
}

/// Panel position near the cursor, clamped later by the panel itself.
fn cursor_position() -> (i32, i32) {
    unsafe {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut point = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut point) == 0 {
            return (-1, -1);
        }
        (point.x + 18, point.y + 18)
    }
}

/// Positions the panel next to a captured region (selection panel parity).
fn region_position(rect: (i32, i32, i32, i32)) -> (i32, i32) {
    (rect.2 + 16, rect.1)
}

fn worker_loop(
    core: Arc<Mutex<AssistCore>>,
    ops: Sender<Op>,
    receiver: Receiver<Op>,
    proxy: EventLoopProxy<UserEvent>,
    _log: Arc<WorkerLog>,
) {
    let mut screen = ScreenState::default();
    while let Ok(op) = receiver.recv() {
        match op {
            Op::Ipc { id, values } => {
                // The page language rides every bridge call (scope labels and
                // quick questions follow it).
                if let Some(language) = values.get("language").and_then(Value::as_str) {
                    screen.english = language == "en";
                }
                let (ok, payload, error) = handle_ipc(&core, &mut screen, &values, &ops, &proxy);
                let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
            }
            Op::ServerReady { base, token } => {
                screen.server = Some((base.clone(), token.clone()));
                refresh_server_state(&base, &token, &ops);
            }
            Op::ServerStatus { preferences, has_key, issue } => {
                screen.preferences = preferences;
                screen.has_key = has_key;
                screen.server_issue = issue;
            }
            Op::OverlayCaptured { rect } => {
                screen.overlay_active = false;
                REGION_EPOCH.fetch_add(1, Ordering::SeqCst);
                let english = screen.english;
                let _ = proxy.send_event(UserEvent::AssistOverlay { show: false });
                let (_, excluded) = screen_settings(&core);
                if screen::region_overlaps_excluded(rect, &excluded) {
                    capture_failed(&mut screen, &proxy, REGION_BLOCKED.to_string());
                } else {
                    start_capture(
                        &core,
                        &mut screen,
                        &ops,
                        &proxy,
                        CaptureRequest::Region { rect, english },
                        &excluded,
                    );
                }
            }
            Op::RegionCancelled => {
                if screen.overlay_active {
                    screen.overlay_active = false;
                    REGION_EPOCH.fetch_add(1, Ordering::SeqCst);
                    let _ = proxy.send_event(UserEvent::AssistOverlay { show: false });
                }
            }
            Op::PanelClose => {
                screen.session = None;
                screen.overlay_active = false;
                REGION_EPOCH.fetch_add(1, Ordering::SeqCst);
                let _ = proxy.send_event(UserEvent::AssistPanel { show: false, x: -1, y: -1 });
            }
            Op::PanelCopy => {
                let mut note = String::new();
                if let Some(session) = screen.session.as_ref() {
                    if session.result.is_empty() {
                        note = "还没有可复制的回答。".into();
                    } else {
                        let payload = clipboard::WritePayload::Text { text: session.result.clone() };
                        note = match clipboard::write_clipboard(&payload, false) {
                            Ok(()) => "已复制回答。".into(),
                            Err(message) => message,
                        };
                    }
                }
                if !note.is_empty() {
                    let _ = proxy.send_event(UserEvent::AssistNote { status: String::new(), note });
                }
            }
            Op::PanelWindowList => {
                let (_, excluded) = screen_settings(&core);
                screen.windows = screen::list_windows(&excluded);
                let rows = screen.windows.iter().map(screen::WindowEntry::display).collect();
                let _ = proxy.send_event(UserEvent::AssistWindowList { windows: rows });
            }
            Op::PanelBack => {
                match screen.session.as_ref() {
                    Some(session) => {
                        let _ = proxy.send_event(UserEvent::AssistResume { scope: session.scope.clone() });
                    }
                    None => {
                        let _ = proxy.send_event(UserEvent::AssistPanel { show: false, x: -1, y: -1 });
                    }
                }
            }
            Op::PanelWindowSelected { index } => {
                let Some(entry) = screen.windows.get(index).cloned() else { continue };
                let (_, excluded) = screen_settings(&core);
                start_capture(&core, &mut screen, &ops, &proxy, CaptureRequest::Window { rect: entry.rect, label: entry.display() }, &excluded);
            }
            Op::PanelRegion => {
                let (_, excluded) = screen_settings(&core);
                begin_region_select(&mut screen, &ops, &proxy, &excluded);
            }
            Op::PanelAsk { text } => {
                ask(&core, &mut screen, &ops, &proxy, text.trim().to_string());
            }
            Op::PanelQuick { kind } => {
                if let Some(kind) = screen::QuickKind::from_index(kind) {
                    let english = screen.english;
                    let language = screen.translation_language();
                    ask(&core, &mut screen, &ops, &proxy, kind.question(english, &language));
                }
            }
            Op::Captured { token, png, scope, masked } => {
                let matches = screen.session.as_ref().is_some_and(|session| session.token == token);
                if !matches {
                    continue;
                }
                let fitted = screen::fit_png_budget(png.clone(), screen::IMAGE_BUDGET);
                let Some(session) = screen.session.as_mut() else { continue };
                session.scope = scope.clone();
                session.png_base64 = Some(base64_encode(&fitted));
                session.working = false;
                let note = if masked && !screen.english { "已遮盖排除的应用区域。".to_string() } else { String::new() };
                let _ = proxy.send_event(UserEvent::AssistContext { scope, note });
                let _ = proxy.send_event(UserEvent::AssistThumbnail { png });
                let (x, y) = session.position;
                let _ = proxy.send_event(UserEvent::AssistPanel { show: true, x, y });
            }
            Op::CaptureFailed { token, message } => {
                let matches = screen.session.as_ref().is_some_and(|session| session.token == token);
                if matches {
                    capture_failed(&mut screen, &proxy, message);
                }
            }
            Op::StreamDelta { generation, text } => {
                // Display updates ride the thread's UserEvent; the worker only
                // keeps the session buffer (selection parity).
                if let Some(session) = screen.session.as_mut() {
                    if generation == session.generation {
                        session.result.push_str(&text);
                    }
                }
            }
            Op::StreamDone { generation, ok, text } => {
                let Some(session) = screen.session.as_mut() else { continue };
                if generation != session.generation {
                    continue;
                }
                session.working = false;
                if ok {
                    if !text.trim().is_empty() {
                        session
                            .history
                            .push(("user".into(), std::mem::take(&mut session.pending_question)));
                        session.history.push(("assistant".into(), text.clone()));
                        session.result = text.clone();
                    } else {
                        // The panel shows the correction from the thread's
                        // empty-result follow-up (no history entry).
                        session.result.clear();
                    }
                } else {
                    session.result.clear();
                }
            }
        }
    }
}

fn capture_failed(screen: &mut ScreenState, proxy: &EventLoopProxy<UserEvent>, message: String) {
    let position = screen.session.as_ref().map(|session| session.position).unwrap_or((-1, -1));
    screen.session = None;
    let _ = proxy.send_event(UserEvent::AssistNote { status: String::new(), note: message });
    let _ = proxy.send_event(UserEvent::AssistPanel { show: true, x: position.0, y: position.1 });
}

// ---------------------------------------------------------------------------
// Capture pipeline

enum CaptureRequest {
    /// The whole display under the pointer, excluded windows masked.
    FullScreen { rect: (i32, i32, i32, i32), english: bool },
    /// A user-drawn region (overlaps with excluded apps were rejected earlier).
    Region { rect: (i32, i32, i32, i32), english: bool },
    /// A single picked window; overlapping excluded windows are masked.
    Window { rect: (i32, i32, i32, i32), label: String },
}

fn start_capture(
    _core: &Arc<Mutex<AssistCore>>,
    screen: &mut ScreenState,
    ops: &Sender<Op>,
    proxy: &EventLoopProxy<UserEvent>,
    request: CaptureRequest,
    excluded: &[String],
) {
    let token = screen.next_token();
    let (rect, scope, position, masked, masks) = match &request {
        CaptureRequest::FullScreen { rect, english } => {
            let masks = screen::excluded_masks(*rect, excluded);
            let (width, height) = (rect.2 - rect.0, rect.3 - rect.1);
            (
                *rect,
                screen::full_screen_scope(*english, width, height, !masks.is_empty()),
                cursor_position(),
                !masks.is_empty(),
                masks,
            )
        }
        CaptureRequest::Region { rect, english } => {
            let (width, height) = (rect.2 - rect.0, rect.3 - rect.1);
            let apps = screen::region_apps(*rect, excluded);
            (
                *rect,
                screen::region_scope(*english, width, height, &apps),
                region_position(*rect),
                false,
                Vec::new(),
            )
        }
        CaptureRequest::Window { rect, label } => {
            let masks = screen::excluded_masks(*rect, excluded);
            (*rect, label.clone(), cursor_position(), !masks.is_empty(), masks)
        }
    };
    // The panel hides for every capture: its own pixels must not leak into
    // the shot (Mac filters its own panels out of ScreenCaptureKit; DXGI
    // cannot).
    let _ = proxy.send_event(UserEvent::AssistPanel { show: false, x: -1, y: -1 });
    screen.session = Some(ScreenSession {
        token,
        scope: String::new(),
        png_base64: None,
        result: String::new(),
        history: Vec::new(),
        pending_question: String::new(),
        working: true,
        generation: 0,
        position,
    });
    let ops = ops.clone();
    std::thread::Builder::new()
        .name("assist-capture".into())
        .spawn(move || {
            let outcome = (|| -> Result<Vec<u8>, String> {
                let (mut rgba, width, height) = crate::capture::capture_region_rgba(rect)?;
                let local = screen::local_masks(&masks, (rect.0, rect.1), (width, height));
                if !local.is_empty() {
                    screen::mask_rgba(&mut rgba, width, &local);
                }
                crate::capture::encode_png(&rgba, width, height)
            })();
            match outcome {
                Ok(png) => {
                    let _ = ops.send(Op::Captured { token, png, scope, masked });
                }
                Err(message) => {
                    let _ = ops.send(Op::CaptureFailed { token, message: format!("屏幕捕获失败：{message}") });
                }
            }
        })
        .ok();
}

fn begin_region_select(
    screen: &mut ScreenState,
    ops: &Sender<Op>,
    proxy: &EventLoopProxy<UserEvent>,
    _excluded: &[String],
) {
    REGION_EPOCH.fetch_add(1, Ordering::SeqCst);
    screen.overlay_active = true;
    let _ = proxy.send_event(UserEvent::AssistPanel { show: false, x: -1, y: -1 });
    let _ = proxy.send_event(UserEvent::AssistOverlay { show: true });
    let epoch = REGION_EPOCH.load(Ordering::SeqCst);
    watch_region_escape_with(epoch, ops.clone());
}

/// Esc cancels the region overlay (the overlay window never takes focus, so a
/// key hook is overkill; a short polling window is enough).
fn watch_region_escape_with(epoch: u64, ops: Sender<Op>) {
    std::thread::spawn(move || {
        for _ in 0..600 {
            std::thread::sleep(Duration::from_millis(80));
            if REGION_EPOCH.load(Ordering::SeqCst) != epoch {
                return;
            }
            unsafe {
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
                if GetAsyncKeyState(0x1B /* VK_ESCAPE */) as u16 & 0x8000 != 0 {
                    let _ = ops.send(Op::RegionCancelled);
                    return;
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Asking (Mac AssistInteraction.ask parity over the /api/selection stream)

fn ask(
    core: &Arc<Mutex<AssistCore>>,
    screen: &mut ScreenState,
    ops: &Sender<Op>,
    proxy: &EventLoopProxy<UserEvent>,
    question: String,
) {
    if question.is_empty() {
        return;
    }
    let (enabled, _) = screen_settings(core);
    let failure = |proxy: &EventLoopProxy<UserEvent>, note: String| {
        let _ = proxy.send_event(UserEvent::AssistNote { status: String::new(), note });
    };
    if !enabled {
        failure(proxy, NOT_ENABLED.into());
        return;
    }
    if !screen.configured() {
        failure(proxy, NOT_CONFIGURED.into());
        return;
    }
    let Some(session) = screen.session.as_ref() else { return };
    if session.working || session.png_base64.is_none() {
        return;
    }
    if !screen.image_input_confirmed() {
        failure(proxy, NO_IMAGE_NOTE.into());
        return;
    }
    let Some((base, token)) = screen.server.clone() else {
        failure(proxy, SERVER_NOT_READY.into());
        return;
    };
    let generation = session.generation + 1;
    let language = if screen.english { "en" } else { "zh-CN" };
    let image = json!({ "base64": session.png_base64.clone().unwrap_or_default() });
    let history: Vec<Value> = session
        .history
        .iter()
        .map(|(role, turn)| json!({ "role": role, "text": turn }))
        .collect();
    let payload = if history.is_empty() {
        // First ask: the scope label introduces the picture (Windows has no
        // local OCR, so there is no extracted text to send).
        json!({
            "op": "stream",
            "action": "ask",
            "question": question,
            "text": session.scope,
            "language": language,
            "image": image,
            "history": [],
        })
    } else {
        json!({
            "op": "stream",
            "action": "ask",
            "question": question,
            "text": "",
            "language": language,
            "image": image,
            "history": history,
        })
    };
    let session = screen.session.as_mut().expect("session checked above");
    session.generation = generation;
    session.working = true;
    session.pending_question = question;
    session.result.clear();
    let _ = proxy.send_event(UserEvent::AssistBegin { generation });
    spawn_stream(&base, &token, generation, payload, ops.clone(), proxy);
}

/// One streaming request: POST /api/selection and forward the normalized SSE
/// events to the panel (UserEvent) and the worker (Op) as they arrive —
/// selection::spawn_stream parity (the worker records the conversation).
fn spawn_stream(
    base: &str,
    token: &str,
    generation: u64,
    payload: Value,
    ops: Sender<Op>,
    proxy: &EventLoopProxy<UserEvent>,
) {
    let fail_ops = ops.clone();
    let fail = move |proxy: &EventLoopProxy<UserEvent>, message: String| {
        let _ = proxy.send_event(UserEvent::AssistDone { generation, ok: false, text: message.clone() });
        let _ = fail_ops.send(Op::StreamDone { generation, ok: false, text: message });
    };
    let agent = ureq::AgentBuilder::new().timeout_connect(STREAM_CONNECT_TIMEOUT).build();
    let proxy = proxy.clone();
    let base = base.to_owned();
    let token = token.to_owned();
    std::thread::Builder::new()
        .name("assist-stream".into())
        .spawn(move || {
            let outcome = agent
                .post(&format!("{base}/api/selection"))
                .set("X-Air-Token", &token)
                .set("Content-Type", "application/json")
                .send_string(&payload.to_string());
            let response = match outcome {
                Ok(response) => response,
                Err(ureq::Error::Status(status, response)) => {
                    let text = response.into_string().unwrap_or_default();
                    fail(&proxy, format!("请求失败（HTTP {status}）：{}", first_error_message(&text)));
                    return;
                }
                Err(error) => {
                    fail(&proxy, format!("无法连接本机服务：{error}"));
                    return;
                }
            };
            let reader = std::io::BufReader::new(response.into_reader());
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Some(data) = line.strip_prefix("data: ") else { continue };
                let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
                match event.get("type").and_then(Value::as_str) {
                    Some("delta") => {
                        let text = event.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
                        if !text.is_empty() {
                            let _ = proxy.send_event(UserEvent::AssistDelta { generation, text: text.clone() });
                            let _ = ops.send(Op::StreamDelta { generation, text });
                        }
                    }
                    Some("done") => {
                        let text = event.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
                        if text.trim().is_empty() {
                            fail(&proxy, "模型返回了空回答。".to_string());
                            return;
                        }
                        let _ = proxy.send_event(UserEvent::AssistDone { generation, ok: true, text: text.clone() });
                        let _ = ops.send(Op::StreamDone { generation, ok: true, text });
                        return;
                    }
                    Some("error") => {
                        let text = event.get("message").and_then(Value::as_str).unwrap_or("模型服务返回错误").to_string();
                        fail(&proxy, text);
                        return;
                    }
                    _ => continue,
                }
            }
            fail(&proxy, "回答流在完成前中断了。".to_string());
        })
        .ok();
}

fn first_error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.chars().take(120).collect())
}

/// Pulls server-side state (preferences + key presence) once the server is up;
/// the round trip reports back through the channel (worker owns ScreenState).
fn refresh_server_state(base: &str, token: &str, ops: &Sender<Op>) {
    let base = base.to_owned();
    let token = token.to_owned();
    let ops = ops.clone();
    std::thread::spawn(move || {
        let outcome = server_call(&base, &token, &json!({ "op": "status" }), Duration::from_secs(30));
        if let Ok(result) = outcome {
            let _ = ops.send(Op::ServerStatus {
                preferences: result.get("preferences").cloned().unwrap_or(Value::Null),
                has_key: result.get("hasKey").and_then(Value::as_bool).unwrap_or(false),
                issue: result.get("issue").and_then(Value::as_str).unwrap_or_default().to_owned(),
            });
        }
    });
}

/// One blocking /api/selection round trip (selection::server_call parity).
fn server_call(base: &str, token: &str, body: &Value, timeout: Duration) -> Result<Value, String> {
    let agent = ureq::AgentBuilder::new().timeout(timeout).build();
    let response = agent
        .post(&format!("{base}/api/selection"))
        .set("X-Air-Token", token)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
        .map_err(|error| match error {
            ureq::Error::Status(status, response) => {
                let text = response.into_string().unwrap_or_default();
                format!("请求失败（HTTP {status}）：{}", first_error_message(&text))
            }
            other => format!("无法连接本机服务：{other}"),
        })?;
    let text = response.into_string().map_err(|error| error.to_string())?;
    let value: Value = serde_json::from_str(&text).map_err(|_| "服务返回了无法解析的数据".to_string())?;
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(value.get("error").and_then(Value::as_str).unwrap_or("未知错误").to_string())
    }
}

fn handle_ipc(
    core: &Arc<Mutex<AssistCore>>,
    screen: &mut ScreenState,
    values: &Value,
    ops: &Sender<Op>,
    proxy: &EventLoopProxy<UserEvent>,
) -> (bool, Option<String>, Option<String>) {
    let feature = values.get("feature").and_then(Value::as_str).unwrap_or("smart-clipboard").to_string();
    let op = values.get("op").and_then(Value::as_str).unwrap_or_default().to_string();
    // Screen awareness capture flows never touch the clipboard archive and
    // need the core lock released (start_capture re-reads settings).
    if feature == "screen-awareness" && matches!(op.as_str(), "open" | "region") {
        return handle_screen_open(core, screen, ops, proxy, op == "open");
    }
    let Ok(mut guard) = core.lock() else {
        return write_error("内部状态不可用。".into());
    };
    match op.as_str() {
        "state" => (true, Some(guard.status(&feature).to_string()), None),
        "enable" => {
            let value = values.get("value").and_then(Value::as_bool).unwrap_or(false);
            match feature.as_str() {
                "screen-awareness" => guard.settings.screen_enabled = value,
                _ => guard.settings.history_enabled = value,
            }
            let outcome = guard.save_settings();
            if feature == "screen-awareness" && !value && outcome.is_ok() {
                // Turning the feature off closes the panel and any overlay.
                screen.session = None;
                screen.overlay_active = false;
                REGION_EPOCH.fetch_add(1, Ordering::SeqCst);
                let _ = proxy.send_event(UserEvent::AssistOverlay { show: false });
                let _ = proxy.send_event(UserEvent::AssistPanel { show: false, x: -1, y: -1 });
            }
            match outcome {
                Ok(()) => (true, Some(guard.status(&feature).to_string()), None),
                Err(error) => write_error(error),
            }
        }
        "retention" => {
            let days = values.get("days").and_then(Value::as_u64).unwrap_or(guard.settings.days);
            let limit = values.get("limit").and_then(Value::as_u64).unwrap_or(guard.settings.limit);
            guard.settings.days = days;
            guard.settings.limit = limit;
            match guard.save_settings().and_then(|_| {
                guard.prune();
                guard.save_entries()
            }) {
                Ok(()) => (true, Some(guard.status(&feature).to_string()), None),
                Err(error) => {
                    // Re-load the persisted settings so a rejected value does
                    // not linger in memory.
                    let data_dir = guard.root.parent().map(Path::to_path_buf).unwrap_or_default();
                    *guard = AssistCore::open(&data_dir);
                    write_error(error)
                }
            }
        }
        "exclude" => {
            // The Windows picker arrives with the panel; until then the
            // foreground app is offered as the exclusion target.
            let Some(app) = foreground_app() else {
                return write_error("未找到前台应用，请复制一次内容后再试。".into());
            };
            if !guard.settings.excluded.contains(&app) {
                guard.settings.excluded.push(app.clone());
            }
            match guard.save_settings() {
                Ok(()) => {
                    let mut status = guard.status(&feature);
                    if let Some(object) = status.as_object_mut() {
                        object.insert("issue".into(), Value::String(format!("已排除前台应用：{app}")));
                    }
                    (true, Some(status.to_string()), None)
                }
                Err(error) => write_error(error),
            }
        }
        "unexclude" => {
            let bundle = values.get("bundle").and_then(Value::as_str).unwrap_or_default().to_lowercase();
            guard.settings.excluded.retain(|entry| *entry != bundle);
            match guard.save_settings() {
                Ok(()) => (true, Some(guard.status(&feature).to_string()), None),
                Err(error) => write_error(error),
            }
        }
        "screenPermission" => {
            // No capture permission on Windows; the page just refreshes.
            (true, Some(guard.status(&feature).to_string()), None)
        }
        "open" | "region" => write_error(PANEL_NOTE.into()),
        "record" | "clear" | "cancel" => write_error(SHORTCUT_NOTE.into()),
        _ => write_error("未知的智能辅助操作。".into()),
    }
}

/// Screen-awareness open/region from the settings page (Mac handle()
/// "open"/"region" parity). Capture failures surface on the panel note.
fn handle_screen_open(
    core: &Arc<Mutex<AssistCore>>,
    screen: &mut ScreenState,
    ops: &Sender<Op>,
    proxy: &EventLoopProxy<UserEvent>,
    open: bool,
) -> (bool, Option<String>, Option<String>) {
    let (enabled, excluded) = screen_settings(core);
    if !enabled {
        return write_error(NOT_ENABLED.into());
    }
    if open {
        let Some(monitor) = crate::capture::monitor_rect_at_cursor() else {
            return write_error("未找到可用的显示器。".into());
        };
        if !screen::has_allowed_window(monitor, &excluded) {
            return write_error(REGION_BLOCKED.into());
        }
        start_capture(
            core,
            screen,
            ops,
            proxy,
            CaptureRequest::FullScreen { rect: monitor, english: screen.english },
            &excluded,
        );
    } else {
        begin_region_select(screen, ops, proxy, &excluded);
    }
    // Reply mirrors the Mac bridge: the fresh state snapshot.
    match core.lock() {
        Ok(guard) => (true, Some(guard.status("screen-awareness").to_string()), None),
        Err(_) => (true, None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, kind: &str, at: u64, pinned: bool) -> Entry {
        Entry { id: id.into(), kind: kind.into(), text: format!("内容 {id}"), app: "app.exe".into(), at, pinned, files: Vec::new(), image_base64: None }
    }

    fn core_with(entries: Vec<Entry>) -> AssistCore {
        let mut core = AssistCore {
            root: std::env::temp_dir().join("assist-test-unused"),
            settings: AssistSettings { history_enabled: true, screen_enabled: false, days: 30, limit: 3, excluded: Vec::new() },
            entries,
            load_issue: String::new(),
        };
        core.prune();
        core
    }

    #[test]
    fn prune_drops_old_and_excess_unpinned_entries_but_keeps_pins() {
        let now = now_unix();
        let core = core_with(vec![
            entry("old", "text", now - 40 * 86_400, false),
            entry("pin-old", "text", now - 400 * 86_400, true),
            entry("a", "text", now - 10, false),
            entry("b", "text", now - 20, false),
            entry("c", "text", now - 30, false),
            entry("d", "text", now - 40, false),
        ]);
        let ids: Vec<&str> = core.entries.iter().map(|entry| entry.id.as_str()).collect();
        assert!(!ids.contains(&"old"), "past the 30-day window");
        assert!(ids.contains(&"pin-old"), "pinned entries stay until deleted");
        // Limit 3: newest three unpinned survive.
        assert_eq!(core.entries.iter().filter(|entry| !entry.pinned).count(), 3);
        assert!(ids.contains(&"a") && ids.contains(&"b") && ids.contains(&"c"));
        assert!(!ids.contains(&"d"));
    }

    #[test]
    fn settings_validation_bounds_retention_and_exclusions() {
        let mut settings = AssistSettings::default();
        assert!(settings.validate().is_ok());
        settings.days = 45;
        assert!(settings.validate().is_err());
        settings.days = 30;
        settings.limit = 200;
        assert!(settings.validate().is_err());
        settings.limit = 300;
        settings.excluded = vec![String::new()];
        assert!(settings.validate().is_err());
        settings.excluded = (0..65).map(|index| format!("app{index}.exe")).collect();
        assert!(settings.validate().is_err(), "64 exclusions maximum");
    }

    #[test]
    fn excluded_apps_match_exe_name_prefixes_like_bundle_ids() {
        let mut settings = AssistSettings::default();
        settings.excluded = vec!["keepassxc.exe".into()];
        assert!(!settings.excluded_allows("KeePassXC.exe"));
        assert!(settings.excluded_allows("notepad.exe"));
    }

    #[test]
    fn status_matches_the_assist_settings_page_contract() {
        let core = AssistCore {
            root: std::env::temp_dir().join("assist-test-unused"),
            settings: AssistSettings { history_enabled: false, screen_enabled: true, days: 7, limit: 50, excluded: vec!["secret.exe".into()] },
            entries: Vec::new(),
            load_issue: String::new(),
        };
        let status = core.status("smart-clipboard");
        assert_eq!(status["enabled"], false);
        assert_eq!(status["days"], 7);
        assert_eq!(status["limit"], 50);
        assert_eq!(status["screenPermission"], true);
        assert_eq!(status["accessibility"], true);
        assert_eq!(status["shortcuts"]["history"]["shortcutReady"], false);
        assert_eq!(status["excluded"][0], "secret.exe");
        assert_eq!(status["appNames"]["secret.exe"], "secret");
        let screen = core.status("screen-awareness");
        assert_eq!(screen["enabled"], true, "per-feature enable flag");
    }

    #[test]
    fn entries_round_trip_through_the_archive_json() {
        let original = Entry {
            id: "id1".into(),
            kind: "image".into(),
            text: String::new(),
            app: "app.exe".into(),
            at: 1234,
            pinned: true,
            files: vec!["C:\\a.txt".into()],
            image_base64: Some("aGk=".into()),
        };
        let parsed = entry_from_json(&original.to_json()).unwrap();
        assert_eq!(parsed.id, "id1");
        assert_eq!(parsed.files, vec!["C:\\a.txt".to_string()]);
        assert_eq!(parsed.image_base64.as_deref(), Some("aGk="));
        assert!(parsed.pinned);
        assert!(entry_from_json(&json!({"kind": "text"})).is_none(), "missing required fields rejected");
    }
}
