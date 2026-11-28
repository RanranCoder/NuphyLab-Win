// Smart Clipboard recorder (Windows port of native/assist, scoped to the
// Windows milestone): a background poller records new clipboard payloads
// (text/link/files/image via the pocket capture helpers) into a local JSON
// archive with day/count retention and per-app exclusions, and the
// assistTools bridge answers the AssistSettings page. The history panel,
// its shortcut and screen awareness arrive with later milestones; those ops
// reject with an honest note instead of pretending.
use std::collections::BTreeMap;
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

pub enum Op {
    Ipc { id: i64, values: Value },
}

#[derive(Clone)]
pub struct AssistHandle {
    sender: Sender<Op>,
}

impl AssistHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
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
    // bundle identifier.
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
    let handle = unsafe { windows_sys::Win32::System::Threading::OpenProcess(0x1000, 0, process_id) }; // PROCESS_QUERY_LIMITED_INFORMATION
    if handle.is_null() {
        return None;
    }
    let mut buffer = [0u16; 1024];
    let mut size = buffer.len() as u32;
    let ok = unsafe {
        windows_sys::Win32::System::Threading::QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size)
    };
    unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
    if ok == 0 || size == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buffer[..size as usize]);
    Path::new(&full).file_name().map(|name| name.to_string_lossy().to_lowercase())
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
    std::thread::Builder::new()
        .name("assist-worker".into())
        .spawn(move || worker_loop(core, receiver, proxy))
        .expect("assist worker thread");
    AssistHandle { sender }
}

fn worker_loop(core: Arc<Mutex<AssistCore>>, receiver: Receiver<Op>, proxy: EventLoopProxy<UserEvent>) {
    while let Ok(op) = receiver.recv() {
        match op {
            Op::Ipc { id, values } => {
                let (ok, payload, error) = handle(&core, &values);
                let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
            }
        }
    }
}

fn handle(core: &Arc<Mutex<AssistCore>>, values: &Value) -> (bool, Option<String>, Option<String>) {
    let feature = values.get("feature").and_then(Value::as_str).unwrap_or("smart-clipboard").to_string();
    let op = values.get("op").and_then(Value::as_str).unwrap_or_default().to_string();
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
            match guard.save_settings() {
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
