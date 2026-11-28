// Desktop Shelf worker (Mac DesktopTools + ShelfPanel + DesktopShelfStore
// parity, with the notch drag trigger redesigned as a Windows screen-edge
// strip). The worker owns the store, settings, watcher and shortcut
// recording; the panel and the edge strip are driven through this Op
// channel. All ops answer with the full ShelfState object the settings
// page polls.

pub mod hotkeys;
pub mod panel;
pub mod settings;
pub mod store;
pub mod trigger;
pub mod watcher;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tao::event_loop::EventLoopProxy;

use crate::voiceinput::ConflictContext;
use crate::WorkerLog;
use crate::UserEvent;

use hotkeys::{ShelfHookRuntime, ACTIONS};
use settings::{CollectionSettings, Shortcut, ShelfSettings};
use store::{Payload, ShelfItem, ShelfStore};
use watcher::Watcher;

pub const FEATURE: &str = "desktop-shelf";
const RECORD_TIMEOUT: Duration = Duration::from_secs(15);
const AI_TEXT_LIMIT: usize = 64 * 1024;

pub type SharedCore = Arc<Mutex<ShelfCore>>;
pub type SharedHook = Arc<Mutex<ShelfHookRuntime>>;

pub struct RecordSession {
    pub action: &'static str,
    pub session: String,
    pub reply_id: i64,
}

pub struct ShelfCore {
    root: PathBuf,
    pub settings: ShelfSettings,
    pub collection: CollectionSettings,
    pub store: Option<ShelfStore>,
    pub loading: bool,
    pub load_failed: bool,
    pub notice: String,
    pub recording: Option<RecordSession>,
    pub added: bool,
    pub panel_visible: bool,
    watcher: Watcher,
    trigger_config: String,
    copied_ids: Vec<String>,
    server: Option<(String, String)>,
}

pub enum Op {
    Ipc { id: i64, op: String, values: Value },
    HookAction { action: &'static str },
    RecordCancelled,
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
    RecordTimeout { session: String },
    Collect { paths: Vec<PathBuf> },
    WatcherCollected { paths: Vec<PathBuf>, target: String },
    PanelCommand { command: String, ids: Vec<String> },
    PanelCursorLeft,
    Maintain,
    AiAnswer { ids: Vec<String>, answer: Result<String, String> },
}

#[derive(Clone)]
pub struct ShelfHandle {
    sender: Sender<Op>,
}

impl ShelfHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
    }

    /// A clone of the op channel for hook/watchdog threads.
    pub fn sender(&self) -> Sender<Op> {
        self.sender.clone()
    }
}

pub struct ShelfRuntime {
    pub handle: ShelfHandle,
    pub core: SharedCore,
    pub hook_runtime: SharedHook,
}

pub fn spawn(data_dir: &Path, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>, conflicts: Arc<ConflictContext>) -> ShelfRuntime {
    let root = data_dir.join("shelf");
    let _ = std::fs::create_dir_all(&root);
    let data_dir_owned = data_dir.to_path_buf();
    let (settings, collection) = settings::load(&root);
    let added = membership(data_dir);
    let core = Arc::new(Mutex::new(ShelfCore {
        root: root.clone(),
        settings,
        collection,
        store: None,
        loading: false,
        load_failed: false,
        notice: String::new(),
        recording: None,
        added,
        panel_visible: false,
        watcher: Watcher::default(),
        trigger_config: String::new(),
        copied_ids: Vec::new(),
        server: None,
    }));
    let hook_runtime: SharedHook = Arc::new(Mutex::new(ShelfHookRuntime::new()));
    let (sender, receiver) = channel::<Op>();
    let worker_core = core.clone();
    let worker_hook = hook_runtime.clone();
    let trigger_thread = Arc::new(AtomicU32::new(0));
    let worker_trigger = trigger_thread.clone();
    let worker_proxy = proxy.clone();
    let worker_sender = sender.clone();
    std::thread::Builder::new()
        .name("shelf-worker".into())
        .spawn(move || worker_loop(worker_core, worker_hook, worker_trigger, worker_proxy, conflicts, receiver, worker_sender, log.clone(), data_dir_owned))
        .expect("shelf worker thread");
    // Prune on open and then hourly (Mac cleanup timer parity).
    let ticker = sender.clone();
    std::thread::Builder::new()
        .name("shelf-maintain".into())
        .spawn(move || {
            let _ = ticker.send(Op::Maintain);
            loop {
                std::thread::sleep(Duration::from_secs(3600));
                let _ = ticker.send(Op::Maintain);
            }
        })
        .expect("shelf maintain thread");
    trigger::spawn_strip(sender.clone(), trigger_thread.clone());
    ShelfRuntime { handle: ShelfHandle { sender }, core, hook_runtime }
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    core: SharedCore,
    hook_runtime: SharedHook,
    trigger_thread: Arc<AtomicU32>,
    proxy: EventLoopProxy<UserEvent>,
    conflicts: Arc<ConflictContext>,
    receiver: Receiver<Op>,
    sender: Sender<Op>,
    log: Arc<WorkerLog>,
    data_dir: PathBuf,
) {
    while let Ok(op) = receiver.recv() {
        match op {
            Op::Ipc { id, op, values } => {
                let mut guard = core.lock().unwrap();
                handle_ipc(&mut guard, &hook_runtime, &trigger_thread, &data_dir, id, &op, &values, &proxy, &sender);
                if !guard.notice.is_empty() {
                    log.append(format!("[shelf] {op}: {}\n", guard.notice).as_bytes());
                }
            }
            Op::HookAction { action } => {
                let mut guard = core.lock().unwrap();
                run_action(&mut guard, &hook_runtime, &data_dir, action, &proxy);
            }
            Op::RecordCancelled => {
                let mut guard = core.lock().unwrap();
                let reply_id = guard.recording.as_ref().map(|r| r.reply_id).unwrap_or(0);
                guard.recording = None;
                {
                    let mut runtime = hook_runtime.lock().unwrap();
                    runtime.recording = false;
                }
                reply_snapshot(&guard, &proxy, reply_id);
                push_settings_changed(&proxy);
            }
            Op::Recorded { key_code, modifiers, mouse_button } => {
                let mut guard = core.lock().unwrap();
                let (action, reply_id) = {
                    let Some(recording) = guard.recording.as_ref() else { continue };
                    (recording.action, recording.reply_id)
                };
                // Conflict checks mirror colorpicker: codex slots, the smart
                // selection chord, and the shelf's own three actions.
                let mut issue = crate::voiceinput::chord_conflict(
                    key_code,
                    modifiers,
                    mouse_button,
                    &conflicts,
                    "此快捷键已被 Codex / AI 功能占用，请更换。 / This shortcut is used by Codex / AI features.",
                    "此快捷键已用于智能框选，请更换。 / This shortcut is used by Smart Selection.",
                );
                if issue.is_none() {
                    issue = internal_conflict(&guard, action, key_code, modifiers, mouse_button);
                }
                guard.recording = None;
                {
                    let mut runtime = hook_runtime.lock().unwrap();
                    runtime.recording = false;
                }
                match issue {
                    Some(message) => reply(&proxy, reply_id, false, None, Some(message)),
                    None => {
                        guard.store_recorded(action, key_code, modifiers, mouse_button);
                        refresh(&mut guard, &hook_runtime, &trigger_thread, &sender);
                        let _ = settings::save(&guard.root, &guard.settings, &guard.collection);
                        reply_snapshot(&guard, &proxy, reply_id);
                        push_settings_changed(&proxy);
                    }
                }
            }
            Op::RecordTimeout { session } => {
                let mut guard = core.lock().unwrap();
                let active = guard.recording.as_ref().is_some_and(|r| r.session == session);
                if active {
                    let reply_id = guard.recording.as_ref().map(|r| r.reply_id).unwrap_or(0);
                    guard.recording = None;
                    {
                        let mut runtime = hook_runtime.lock().unwrap();
                        runtime.recording = false;
                    }
                    reply(&proxy, reply_id, false, None, Some("录制超时，请点击快捷键后重试。 / Recording timed out. Click the shortcut and try again.".into()));
                }
            }
            Op::Collect { paths } => {
                let mut guard = core.lock().unwrap();
                collect(&mut guard, paths, None, &proxy);
            }
            Op::WatcherCollected { paths, target } => {
                let mut guard = core.lock().unwrap();
                collect(&mut guard, paths, Some(target), &proxy);
            }
            Op::PanelCommand { command, ids } => {
                let mut guard = core.lock().unwrap();
                panel_command(&mut guard, &hook_runtime, &data_dir, &command, &ids, &proxy, &sender);
            }
            Op::PanelCursorLeft => {
                let mut guard = core.lock().unwrap();
                if guard.settings.collapse {
                    guard.panel_visible = false;
                    {
                        let mut runtime = hook_runtime.lock().unwrap();
                        runtime.panel_open = false;
                    }
                    let _ = proxy.send_event(UserEvent::ShelfPanel { show: false });
                }
            }
            Op::Maintain => {
                let mut guard = core.lock().unwrap();
                if guard.store.is_some() {
                    prune(&mut guard);
                }
            }
            Op::AiAnswer { ids, answer } => {
                let mut guard = core.lock().unwrap();
                match answer {
                    Ok(text) => {
                        if guard.store.is_none() {
                            load_store(&mut guard);
                        }
                        let Some(store) = guard.store.as_mut() else { continue };
                        let active = store.active_id().to_string();
                        let name = format!("AI 总结 {}.txt", chrono_short());
                        match store.add_to(&active, vec![Payload::Bytes(name, "text".into(), text.into_bytes())]) {
                            Ok(_) => guard.notice = String::new(),
                            Err(message) => guard.notice = message,
                        }
                    }
                    Err(message) => guard.notice = message,
                }
                let _ = ids;
                let _ = proxy.send_event(UserEvent::ShelfPanelRefresh);
                push_settings_changed(&proxy);
            }
        }
    }
}

fn chrono_short() -> String {
    // Compact timestamp for generated titles; the shelf is not date-precise.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{now}")
}

fn reply(proxy: &EventLoopProxy<UserEvent>, id: i64, ok: bool, payload: Option<String>, error: Option<String>) {
    let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
}

fn push_settings_changed(proxy: &EventLoopProxy<UserEvent>) {
    let _ = proxy.send_event(UserEvent::ShelfSettingsChanged);
}

/// Whether the desktop-shelf sidebar feature is enabled (Mac membership
/// parity: the shelf only exists once added in Feature Center).
fn membership(data_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(data_dir.join("sidebar-features.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let features = value
        .as_object()
        .and_then(|object| object.get("features").cloned())
        .unwrap_or_else(|| value.clone());
    features
        .as_array()
        .map(|list| list.iter().any(|entry| entry.as_str() == Some(FEATURE)))
        .unwrap_or(false)
}

fn internal_conflict(core: &ShelfCore, action: &str, key_code: u16, modifiers: u64, mouse_button: Option<u16>) -> Option<String> {
    let occupied = |chord: &Shortcut| match (mouse_button, chord.mouse_button) {
        (Some(button), Some(other)) => button == other && modifiers == chord.modifiers,
        (None, None) => key_code == chord.key_code && modifiers == chord.modifiers,
        _ => false,
    };
    for (name, chord) in [
        ("shelf", core.settings.keys.shelf.as_ref()),
        ("clipboard", core.settings.keys.clipboard.as_ref()),
        ("batch", core.settings.keys.batch.as_ref()),
    ] {
        let Some(chord) = chord else { continue };
        if name != action && occupied(chord) {
            return Some("此快捷键已用于桌面临时暂存台。 / This shortcut is used by Desktop Shelf.".into());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Store lifecycle

fn load_store(core: &mut ShelfCore) {
    if core.store.is_some() || core.loading || core.load_failed {
        return;
    }
    core.loading = true;
    let result = ShelfStore::open(&core.root, "我的暂存台");
    core.loading = false;
    match result {
        Ok(mut store) => {
            store.days = core.settings.days.max(1.0) as i64;
            store.max_bytes = (core.settings.mb.max(32.0) as i64) * 1024 * 1024;
            let _ = store.prune(&[]);
            core.store = Some(store);
        }
        Err(message) => {
            core.load_failed = true;
            core.notice = message;
        }
    }
}

fn prune(core: &mut ShelfCore) {
    let protected: Vec<String> = core.copied_ids.clone();
    if let Some(store) = core.store.as_mut() {
        let _ = store.prune(&protected);
    }
}

fn stop_shelf(core: &mut ShelfCore, hook_runtime: &SharedHook, trigger_thread: &AtomicU32) {
    core.watcher.stop();
    let thread_id = trigger_thread.load(Ordering::SeqCst);
    if thread_id != 0 {
        trigger::configure(thread_id, false, &trigger::Placement::Notch);
    }
    {
        let mut runtime = hook_runtime.lock().unwrap();
        runtime.enabled = false;
        runtime.recording = false;
    }
    core.trigger_config = String::new();
}

/// Reconfigures hooks, trigger and watcher after any settings change (Mac
/// DesktopTools.refresh parity).
fn refresh(core: &mut ShelfCore, hook_runtime: &SharedHook, trigger_thread: &AtomicU32, sender: &Sender<Op>) {
    let active = core.added && core.settings.enabled;
    if !active {
        stop_shelf(core, hook_runtime, trigger_thread);
        return;
    }
    if core.store.is_none() {
        load_store(core);
    }
    if let Some(store) = core.store.as_mut() {
        store.days = core.settings.days.max(1.0) as i64;
        store.max_bytes = (core.settings.mb.max(32.0) as i64) * 1024 * 1024;
    }
    {
        let mut runtime = hook_runtime.lock().unwrap();
        runtime.enabled = core.store.is_some();
        runtime.panel_open = core.panel_visible;
        let chords = &mut runtime.chords;
        for (index, action) in ACTIONS.iter().enumerate() {
            let chord = match *action {
                "shelf" => core.settings.keys.shelf.as_ref(),
                "clipboard" => core.settings.keys.clipboard.as_ref(),
                _ => core.settings.keys.batch.as_ref(),
            };
            chords[index] = match chord {
                Some(shortcut) => hotkeys::Chord {
                    key_vk: Some(shortcut.key_code),
                    key_modifiers: shortcut.modifiers,
                    mouse_button: shortcut.mouse_button,
                    mouse_modifiers: shortcut.modifiers,
                },
                None => hotkeys::Chord::default(),
            };
        }
    }
    // Trigger: restart only when the geometry signature changed.
    let placement = trigger::Placement::resolve(core.settings.notch, &core.settings.edge);
    let signature = format!("{placement:?}");
    if signature != core.trigger_config {
        core.trigger_config = signature;
        let thread_id = trigger_thread.load(Ordering::SeqCst);
        if thread_id != 0 {
            match &placement {
                Some(resolved) => trigger::configure(thread_id, core.store.is_some(), resolved),
                None => trigger::configure(thread_id, false, &trigger::Placement::Notch),
            }
        }
    }
    refresh_watcher(core, sender);
}

fn refresh_watcher(core: &mut ShelfCore, sender: &Sender<Op>) {
    let active = core.added && core.settings.enabled && core.collection.enabled && core.store.is_some();
    if !active {
        if core.watcher.status() != "off" {
            core.watcher.stop();
        }
        return;
    }
    let rules = core.collection.rules.clone();
    let collector: Arc<watcher::Collector> = {
        let sender = sender.clone();
        Arc::new(move |paths, target| {
            let _ = sender.send(Op::WatcherCollected { paths, target });
        })
    };
    core.watcher.start(rules, collector);
}

// ---------------------------------------------------------------------------
// Ingest

fn reference_items(paths: Vec<PathBuf>) -> Vec<ShelfItem> {
    paths
        .into_iter()
        .filter_map(|path| ShelfStore::reference_item(&path, crate::pocket::store::uuid_v4()).ok())
        .collect()
}

fn collect(core: &mut ShelfCore, paths: Vec<PathBuf>, target: Option<String>, proxy: &EventLoopProxy<UserEvent>) {
    if !core.added || !core.settings.enabled {
        return;
    }
    if core.store.is_none() {
        load_store(core);
    }
    let Some(store) = core.store.as_mut() else {
        core.notice = core_notice(core);
        push_settings_changed(proxy);
        return;
    };
    let result = match target {
        Some(target) => {
            let items = reference_items(paths);
            store.append_collected(items, &target)
        }
        None => {
            let active = store.active_id().to_string();
            let payloads: Vec<Payload> = paths.into_iter().map(Payload::Reference).collect();
            store.add_to(&active, payloads).map(|_| ())
        }
    };
    match result {
        Ok(()) => {
            core.notice = String::new();
            let _ = proxy.send_event(UserEvent::ShelfPanelRefresh);
        }
        Err(message) => core.notice = message,
    }
    push_settings_changed(proxy);
}

fn core_notice(core: &ShelfCore) -> String {
    if core.load_failed {
        core.notice.clone()
    } else {
        "暂存台不可用。 / Shelf unavailable".into()
    }
}

// ---------------------------------------------------------------------------
// Shortcut actions

fn run_action(core: &mut ShelfCore, hook_runtime: &SharedHook, data_dir: &Path, action: &str, proxy: &EventLoopProxy<UserEvent>) {
    if core.recording.is_some() || !core.added || !core.settings.enabled {
        return;
    }
    if core.store.is_none() {
        load_store(core);
    }
    if core.store.is_none() {
        return;
    }
    match action {
        "shelf" => {
            let show = !core.panel_visible;
            core.panel_visible = show;
            {
                let mut runtime = hook_runtime.lock().unwrap();
                runtime.panel_open = show;
            }
            let _ = proxy.send_event(UserEvent::ShelfPanel { show });
        }
        "clipboard" => {
            add_clipboard(core, proxy);
            core.panel_visible = true;
            {
                let mut runtime = hook_runtime.lock().unwrap();
                runtime.panel_open = true;
            }
            let _ = proxy.send_event(UserEvent::ShelfPanel { show: true });
        }
        "batch" => {
            core.panel_visible = true;
            {
                let mut runtime = hook_runtime.lock().unwrap();
                runtime.panel_open = true;
            }
            let _ = proxy.send_event(UserEvent::ShelfPanel { show: true });
            // Batch acts on the panel's selection, which lives on the UI
            // thread; the panel pushes PanelCommand { command: "batch" }.
            let _ = data_dir;
        }
        _ => {}
    }
}

fn add_clipboard(core: &mut ShelfCore, proxy: &EventLoopProxy<UserEvent>) {
    let Some(store) = core.store.as_mut() else { return };
    let captured = match crate::pocket::clipboard::capture() {
        Ok(captured) => captured,
        Err(message) => {
            core.notice = message;
            return;
        }
    };
    let payloads: Vec<Payload> = match captured.kind {
        "files" => captured.files.unwrap_or_default().into_iter().map(Payload::Reference).collect(),
        "image" => captured
            .image_png
            .map(|png| vec![Payload::Bytes("Image.png".into(), "image".into(), png)])
            .unwrap_or_default(),
        "link" => captured
            .text
            .map(|text| vec![Payload::Bytes(format!("{}.txt", stem(&text)), "link".into(), text.into_bytes())])
            .unwrap_or_default(),
        _ if captured.rich_html.as_ref().is_some_and(|html| !html.is_empty()) => {
            vec![Payload::Bytes("Text.rtf".into(), "rich".into(), captured.rich_html.unwrap_or_default())]
        }
        _ => captured
            .text
            .map(|text| vec![Payload::Bytes(format!("{}.txt", stem(&text)), "text".into(), text.into_bytes())])
            .unwrap_or_default(),
    };
    if payloads.is_empty() {
        core.notice = "没有支持的内容。 / No supported items".into();
        return;
    }
    match store.add(payloads) {
        Ok(_) => {
            core.notice = String::new();
            let _ = proxy.send_event(UserEvent::ShelfPanelRefresh);
        }
        Err(message) => core.notice = message,
    }
}

fn stem(text: &str) -> String {
    let trimmed = text.trim();
    let short: String = trimmed.chars().take(40).collect();
    let cleaned: String = short.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "text".into()
    } else {
        cleaned.replace('\\', "-").replace('/', "-").replace(':', "-")
    }
}

// ---------------------------------------------------------------------------
// Panel commands

fn panel_command(core: &mut ShelfCore, hook_runtime: &SharedHook, data_dir: &Path, command: &str, ids: &[String], proxy: &EventLoopProxy<UserEvent>, sender: &Sender<Op>) {
    if command == "close" {
        core.panel_visible = false;
        {
            let mut runtime = hook_runtime.lock().unwrap();
            runtime.panel_open = false;
        }
        let _ = proxy.send_event(UserEvent::ShelfPanel { show: false });
        return;
    }
    // Batch/AI own the whole core: they re-resolve the store themselves, so
    // they run before the shared store borrow below.
    if command == "batch" {
        run_batch(core, ids, proxy);
        let _ = proxy.send_event(UserEvent::ShelfPanelRefresh);
        push_settings_changed(proxy);
        return;
    }
    if command == "ai" {
        run_ai(core, ids, proxy, sender);
        let _ = proxy.send_event(UserEvent::ShelfPanelRefresh);
        push_settings_changed(proxy);
        return;
    }
    if core.store.is_none() {
        load_store(core);
    }
    let Some(store) = core.store.as_mut() else {
        core.notice = core_notice(core);
        push_settings_changed(proxy);
        return;
    };
    match command {
        "open" => {
            for id in ids.iter().take(5) {
                if let Some(item) = store.shelves().iter().flat_map(|shelf| shelf.items.iter()).find(|item| &item.id == id) {
                    if let Ok(path) = store.item_path(item) {
                        shell_open(&path);
                    }
                }
            }
        }
        "copy" => {
            let mut paths = Vec::new();
            for id in ids {
                if let Some(item) = store.shelves().iter().flat_map(|shelf| shelf.items.iter()).find(|item| &item.id == id) {
                    if let Ok(path) = store.item_path(item) {
                        paths.push(path);
                    }
                }
            }
            if paths.is_empty() {
                core.notice = "原文件无法访问。 / The original file is unavailable".into();
            } else {
                let payload = crate::pocket::clipboard::WritePayload::Files { paths: paths.clone() };
                match crate::pocket::clipboard::write_clipboard(&payload, false) {
                    Ok(()) => {
                        core.copied_ids = ids.to_vec();
                        core.notice = String::new();
                    }
                    Err(message) => core.notice = message,
                }
            }
        }
        "save" => {
            core.notice = save_out(store, ids);
        }
        "remove" => {
            if let Err(message) = store.remove(ids) {
                core.notice = message;
            } else {
                core.notice = String::new();
            }
        }
        "clear" => {
            let confirmed = crate::win::ask_yes_no(
                "清空当前暂存台？将移除其中的全部素材。 / Clear this shelf? All items will be removed.",
                "NuPhyLab",
            );
            if confirmed {
                let active = store.active_id().to_string();
                let all: Vec<String> = store
                    .shelves()
                    .iter()
                    .find(|shelf| shelf.id == active)
                    .map(|shelf| shelf.items.iter().map(|item| item.id.clone()).collect())
                    .unwrap_or_default();
                if let Err(message) = store.remove(&all) {
                    core.notice = message;
                } else {
                    core.notice = String::new();
                }
            }
        }
        _ => {}
    }
    let _ = data_dir;
    let _ = proxy.send_event(UserEvent::ShelfPanelRefresh);
    push_settings_changed(proxy);
}

fn save_out(store: &mut ShelfStore, ids: &[String]) -> String {
    let items: Vec<&ShelfItem> = store
        .shelves()
        .iter()
        .flat_map(|shelf| shelf.items.iter())
        .filter(|item| ids.contains(&item.id))
        .collect();
    if items.is_empty() {
        return "先选择要保存的素材。 / Select items to save first.".into();
    }
    let Some(destination) = crate::win::browse_folder("选择保存位置 / Choose a destination") else {
        return String::new();
    };
    let mut saved = 0usize;
    for item in items {
        let Ok(path) = store.item_path(item) else { continue };
        let Some(name) = path.file_name() else { continue };
        let target = destination.join(name);
        let saved_ok = if path.is_dir() {
            copy_tree(&path, &target)
        } else {
            std::fs::copy(&path, &target).is_ok()
        };
        if saved_ok {
            saved += 1;
        }
    }
    if saved == ids.len() {
        String::new()
    } else {
        format!("已保存 {saved} / {} 项。 / Saved {saved} of {} items.", ids.len(), ids.len())
    }
}

fn copy_tree(source: &Path, target: &Path) -> bool {
    if std::fs::create_dir_all(target).is_err() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(source) else { return false };
    for entry in entries.filter_map(|e| e.ok()) {
        let child = entry.path();
        let Some(name) = child.file_name() else { continue };
        let destination = target.join(name);
        if child.is_dir() {
            if !copy_tree(&child, &destination) {
                return false;
            }
        } else if std::fs::copy(&child, &destination).is_err() {
            return false;
        }
    }
    true
}

fn shell_open(path: &Path) {
    unsafe {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let wide: Vec<u16> = format!("{}\0", path.to_string_lossy()).encode_utf16().collect();
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), wide.as_ptr(), std::ptr::null(), std::ptr::null(), 5);
    }
}

// ---------------------------------------------------------------------------
// Batch processing (dragconvert engine reuse + selection-ai)

fn run_batch(core: &mut ShelfCore, ids: &[String], proxy: &EventLoopProxy<UserEvent>) {
    let action = core.settings.batch_op.clone();
    match action.as_str() {
        "ocr" => {
            core.notice = "本机暂无文字识别，Windows 版该动作尚未提供。 / OCR is not available in this Windows build yet.".into();
            return;
        }
        "montage" => {
            core.notice = "拼图动作尚未提供，可用「打包 ZIP」替代。 / Collage is not available yet; use Create ZIP instead.".into();
            return;
        }
        _ => {}
    }
    if ids.is_empty() {
        core.notice = "先选择要处理的素材。 / Select items to process.".into();
        return;
    }
    if core.store.is_none() {
        load_store(core);
    }
    let Some(store) = core.store.as_mut() else { return };
    let mut files = Vec::new();
    for id in ids {
        if let Some(item) = store.shelves().iter().flat_map(|shelf| shelf.items.iter()).find(|item| &item.id == id) {
            if let Ok(path) = store.item_path(item) {
                files.push(path);
            }
        }
    }
    if files.is_empty() {
        core.notice = "原文件无法访问。 / The original file is unavailable".into();
        return;
    }
    let image_kind = crate::dragconvert::engine::FileKind::Image;
    let pdf_kind = crate::dragconvert::engine::FileKind::Pdf;
    let kinds: Vec<crate::dragconvert::engine::FileKind> = files.iter().map(|path| crate::dragconvert::engine::file_kind(path)).collect();
    let all_images = kinds.iter().all(|kind| *kind == image_kind);
    let all_pdfs = kinds.iter().all(|kind| *kind == pdf_kind);
    let text_like = files.iter().all(|path| {
        ["txt", "md", "csv", "log", "json"]
            .contains(&path.extension().and_then(|ext| ext.to_str()).unwrap_or_default().to_lowercase().as_str())
    });
    let temporary = std::env::temp_dir().join(format!("shelf-batch-{}", crate::pocket::store::uuid_v4()));
    let _ = std::fs::create_dir_all(&temporary);
    let control = crate::dragconvert::engine::JobControl::new();
    let mut prefs = crate::dragconvert::store::DragPreferences::default();
    prefs.output_directory = Some(temporary.to_string_lossy().to_string());
    let engine_result: Result<Vec<PathBuf>, String> = match action.as_str() {
        "zip" => crate::dragconvert::engine::convert(&files, "zip", &prefs, &control).map(|output| vec![output]),
        "compress" if all_images => {
            let mut outputs = Vec::new();
            let mut failure = None;
            for path in &files {
                match crate::dragconvert::engine::convert(std::slice::from_ref(path), "small", &prefs, &control) {
                    Ok(output) => outputs.push(output),
                    Err(message) => {
                        failure = Some(message);
                        break;
                    }
                }
            }
            match failure {
                Some(message) => Err(message),
                None => Ok(outputs),
            }
        }
        "pdf" if all_images => crate::dragconvert::engine::convert(&files, "imagesPDF", &prefs, &control).map(|output| vec![output]),
        "pdf" if all_pdfs && files.len() > 1 => crate::dragconvert::engine::convert(&files, "mergePDF", &prefs, &control).map(|output| vec![output]),
        "merge" if text_like => merge_texts(&files, &temporary).map(|output| vec![output]),
        _ => Err("此操作不适用于所选内容。 / This action is unavailable for this selection.".into()),
    };
    match engine_result {
        Ok(outputs) => {
            let active = store.active_id().to_string();
            match store.adopt(outputs, &active) {
                Ok(_) => core.notice = String::new(),
                Err(message) => core.notice = message,
            }
        }
        Err(message) => core.notice = message,
    }
    let _ = std::fs::remove_dir_all(&temporary);
    let _ = proxy.send_event(UserEvent::ShelfPanelRefresh);
}

fn merge_texts(files: &[PathBuf], temporary: &Path) -> Result<PathBuf, String> {
    let mut joined = String::new();
    for path in files {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        if !joined.is_empty() {
            joined.push_str("\n\n");
        }
        joined.push_str(&text);
    }
    let output = temporary.join("merged.txt");
    std::fs::write(&output, joined).map_err(|e| e.to_string())?;
    Ok(output)
}

fn run_ai(core: &mut ShelfCore, ids: &[String], proxy: &EventLoopProxy<UserEvent>, sender: &Sender<Op>) {
    if ids.is_empty() {
        core.notice = "先选择要处理的素材。 / Select items to process.".into();
        return;
    }
    if core.store.is_none() {
        load_store(core);
    }
    let Some(store) = core.store.as_ref() else { return };
    let mut text = String::new();
    for id in ids {
        let Some(item) = store.shelves().iter().flat_map(|shelf| shelf.items.iter()).find(|item| &item.id == id) else {
            continue;
        };
        let Ok(path) = store.item_path(item) else { continue };
        if path.is_file() {
            if let Ok(content) = std::fs::read_to_string(&path) {
                push_ai_text(&mut text, &item.title, &content);
            }
        }
        if text.len() > AI_TEXT_LIMIT {
            break;
        }
    }
    if text.is_empty() {
        core.notice = "所选素材没有可发送的文本内容。 / The selected items have no text content to send.".into();
        return;
    }
    let Some((base, token)) = core.server.clone() else {
        core.notice = "服务尚未就绪，请稍后重试。 / The service is not ready yet.".into();
        return;
    };
    let body = json!({
        "op": "stream",
        "action": "ask",
        "question": "请总结以下内容要点 / Summarize the key points:",
        "text": text,
        "language": "zh-CN",
        "history": [],
    });
    let sender = sender.clone();
    let ids = ids.to_vec();
    std::thread::Builder::new()
        .name("shelf-ai".into())
        .spawn(move || {
            let answer = stream_collect(&base, &token, &body);
            let _ = sender.send(Op::AiAnswer { ids, answer });
        })
        .expect("shelf ai thread");
    let _ = proxy;
}

fn push_ai_text(text: &mut String, title: &str, content: &str) {
    if text.len() > AI_TEXT_LIMIT {
        return;
    }
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str("### ");
    text.push_str(title);
    text.push('\n');
    let remaining = AI_TEXT_LIMIT.saturating_sub(text.len());
    if content.len() > remaining {
        let mut end = remaining;
        while end > 0 && !content.is_char_boundary(end) {
            end -= 1;
        }
        text.push_str(&content[..end]);
    } else {
        text.push_str(content);
    }
}

/// One blocking /api/selection stream round trip that collects the full
/// answer text (selection spawn_stream pattern, without panel forwarding).
/// Shared with the Key Buddy vision generation.
pub fn stream_collect_pub(base: &str, token: &str, body: &Value) -> Result<String, String> {
    stream_collect(base, token, body)
}

fn stream_collect(base: &str, token: &str, body: &Value) -> Result<String, String> {
    use std::io::BufRead;
    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).build();
    let response = match agent
        .post(&format!("{base}/api/selection"))
        .set("X-Air-Token", token)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
    {
        Ok(response) => response,
        Err(ureq::Error::Status(status, response)) => {
            let text = response.into_string().unwrap_or_default();
            return Err(format!("请求失败（HTTP {status}）：{}", crate::selection::first_error_message(&text)));
        }
        Err(error) => return Err(format!("无法连接本机服务：{error}")),
    };
    let reader = std::io::BufReader::new(response.into_reader());
    let mut answer = String::new();
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Some(data) = line.strip_prefix("data: ") else { continue };
        let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
        match event.get("type").and_then(Value::as_str) {
            Some("delta") => {
                answer.push_str(event.get("text").and_then(Value::as_str).unwrap_or_default());
            }
            Some("done") => {
                let final_text = event.get("text").and_then(Value::as_str).unwrap_or_default();
                if !final_text.is_empty() {
                    answer = final_text.to_string();
                }
                return Ok(answer);
            }
            Some("error") => {
                let message = event.get("message").and_then(Value::as_str).unwrap_or("模型返回错误").to_string();
                return Err(message);
            }
            _ => {}
        }
    }
    if answer.is_empty() {
        Err("模型没有返回内容。 / The model returned no content.".into())
    } else {
        Ok(answer)
    }
}

// ---------------------------------------------------------------------------
// Shortcut recording

fn begin_recording(core: &mut ShelfCore, hook_runtime: &SharedHook, action: &'static str, id: i64, sender: &Sender<Op>) -> Result<(), String> {
    if core.recording.is_some() {
        return Err("已在录制其他快捷键。 / Already recording another shortcut.".into());
    }
    let session = crate::pocket::store::uuid_v4();
    core.recording = Some(RecordSession { action, session: session.clone(), reply_id: id });
    {
        let mut runtime = hook_runtime.lock().unwrap();
        runtime.recording = true;
    }
    let watchdog = sender.clone();
    std::thread::Builder::new()
        .name("shelf-record-watchdog".into())
        .spawn(move || {
            std::thread::sleep(RECORD_TIMEOUT);
            let _ = watchdog.send(Op::RecordTimeout { session });
        })
        .expect("shelf recording watchdog");
    Ok(())
}

fn reply_snapshot(core: &ShelfCore, proxy: &EventLoopProxy<UserEvent>, id: i64) {
    reply(proxy, id, true, Some(snapshot(core).to_string()), None);
}

// ---------------------------------------------------------------------------
// IPC dispatch

fn handle_ipc(
    core: &mut ShelfCore,
    hook_runtime: &SharedHook,
    trigger_thread: &AtomicU32,
    data_dir: &Path,
    id: i64,
    op: &str,
    values: &Value,
    proxy: &EventLoopProxy<UserEvent>,
    sender: &Sender<Op>,
) {
    if op != "status" && !core.added {
        reply(proxy, id, false, None, Some("先在功能中心添加。 / Add this tool in Feature Center first.".into()));
        return;
    }
    match op {
        "status" => reply_snapshot(core, proxy, id),
        "enable" => {
            let yes = values.get("value").and_then(Value::as_bool).unwrap_or(false);
            core.settings.enabled = yes;
            core.notice = String::new();
            core.load_failed = false;
            if yes {
                load_store(core);
            }
            refresh(core, hook_runtime, trigger_thread, sender);
            let _ = settings::save(&core.root, &core.settings, &core.collection);
            reply_snapshot(core, proxy, id);
            push_settings_changed(proxy);
        }
        "record" => {
            let Some(action) = values.get("key").and_then(Value::as_str).and_then(resolve_action) else {
                reply(proxy, id, false, None, Some("此操作不适用于所选内容。 / This action is unavailable for this selection.".into()));
                return;
            };
            match begin_recording(core, hook_runtime, action, id, sender) {
                Ok(()) => {}
                Err(message) => reply(proxy, id, false, None, Some(message)),
            }
        }
        "clear" => {
            let Some(action) = values.get("key").and_then(Value::as_str).and_then(resolve_action) else {
                reply(proxy, id, false, None, Some("此操作不适用于所选内容。 / This action is unavailable for this selection.".into()));
                return;
            };
            match action {
                "shelf" => core.settings.keys.shelf = None,
                "clipboard" => core.settings.keys.clipboard = None,
                _ => core.settings.keys.batch = None,
            }
            refresh(core, hook_runtime, trigger_thread, sender);
            let _ = settings::save(&core.root, &core.settings, &core.collection);
            reply_snapshot(core, proxy, id);
            push_settings_changed(proxy);
        }
        "cancel" => {
            core.recording = None;
            {
                let mut runtime = hook_runtime.lock().unwrap();
                runtime.recording = false;
            }
            reply_snapshot(core, proxy, id);
        }
        "option" => {
            let Some(key) = values.get("key").and_then(Value::as_str) else {
                reply(proxy, id, false, None, Some("此操作不适用于所选内容。 / This action is unavailable for this selection.".into()));
                return;
            };
            let Some(value) = values.get("value") else {
                reply(proxy, id, false, None, Some("此操作不适用于所选内容。 / This action is unavailable for this selection.".into()));
                return;
            };
            match core.settings.apply_option(key, value) {
                Ok(()) => {
                    refresh(core, hook_runtime, trigger_thread, sender);
                    if key == "days" || key == "mb" {
                        prune(core);
                    }
                    let _ = settings::save(&core.root, &core.settings, &core.collection);
                    reply_snapshot(core, proxy, id);
                    push_settings_changed(proxy);
                }
                Err(message) => reply(proxy, id, false, None, Some(message)),
            }
        }
        "collection" => {
            if values.get("chooseFolder").and_then(Value::as_bool).unwrap_or(false) {
                if core.store.is_none() {
                    load_store(core);
                }
                if core.store.is_none() {
                    reply(proxy, id, false, None, Some(core_notice(core)));
                    return;
                }
                let Some(path) = crate::win::browse_folder("选择收集来源文件夹 / Choose a source folder") else {
                    reply_snapshot(core, proxy, id);
                    return;
                };
                core.collection.custom_path = Some(path.to_string_lossy().to_string());
                match configure_collection(core, values, hook_runtime, trigger_thread, sender) {
                    Ok(()) => {
                        let _ = settings::save(&core.root, &core.settings, &core.collection);
                        reply_snapshot(core, proxy, id);
                    }
                    Err(message) => reply(proxy, id, false, None, Some(message)),
                }
                push_settings_changed(proxy);
                return;
            }
            if core.store.is_none() {
                load_store(core);
            }
            match configure_collection(core, values, hook_runtime, trigger_thread, sender) {
                Ok(()) => {
                    let _ = settings::save(&core.root, &core.settings, &core.collection);
                    reply_snapshot(core, proxy, id);
                    push_settings_changed(proxy);
                }
                Err(message) => reply(proxy, id, false, None, Some(message)),
            }
        }
        "open" => {
            run_action(core, hook_runtime, data_dir, "shelf", proxy);
            reply_snapshot(core, proxy, id);
        }
        "permission" => {
            // Windows needs no accessibility grant; report ready state only.
            reply_snapshot(core, proxy, id);
        }
        "serverReady" => {
            let base = values.get("base").and_then(Value::as_str).unwrap_or_default().to_string();
            let token = values.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
            core.server = Some((base, token));
        }
        _ => reply(proxy, id, false, None, Some("未知暂存台操作 / Unknown shelf operation".into())),
    }
}

fn resolve_action(action: &str) -> Option<&'static str> {
    ACTIONS.iter().find(|candidate| **candidate == action).copied()
}

fn configure_collection(core: &mut ShelfCore, values: &Value, hook_runtime: &SharedHook, trigger_thread: &AtomicU32, sender: &Sender<Op>) -> Result<(), String> {
    if core.store.is_none() {
        load_store(core);
        if core.store.is_none() {
            return Err(core_notice(core));
        }
    }
    let open: Vec<String> = core.store.as_ref().unwrap().open_shelves().iter().map(|shelf| shelf.id.clone()).collect();
    let previous = core.collection.rules.first().cloned();
    let previous_target = previous
        .as_ref()
        .and_then(|rule| open.iter().find(|id| **id == rule.shelf).cloned())
        .unwrap_or_else(|| core.store.as_ref().unwrap().active_id().to_string());
    let filter = values
        .get("filter")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| previous.as_ref().map(|rule| rule.filter.clone()))
        .unwrap_or_else(|| "all".into());
    if !["all", "images", "documents", "media"].contains(&filter.as_str()) {
        return Err("此操作不适用于所选内容。 / This action is unavailable for this selection.".into());
    }
    if let Some(kind) = values.get("source").and_then(Value::as_str) {
        let rule = settings::collection_rule(kind, core.collection.custom_path.as_deref(), &previous_target, &filter)?;
        core.collection.rules = vec![rule];
    } else if core.collection.rules.is_empty() {
        let rule = settings::collection_rule("screenshots", None, &previous_target, &filter)?;
        core.collection.rules = vec![rule];
    }
    if let Some(target) = values.get("target").and_then(Value::as_str) {
        if !open.iter().any(|id| id == target) {
            return Err("暂存台已切换，请重新选择。 / The shelf changed. Select the items again.".into());
        }
        for rule in core.collection.rules.iter_mut() {
            rule.shelf = target.to_string();
        }
    }
    if values.get("filter").is_some() {
        for rule in core.collection.rules.iter_mut() {
            rule.filter = filter.clone();
        }
    }
    if let Some(enabled) = values.get("enabled").and_then(Value::as_bool) {
        core.collection.enabled = enabled;
    }
    refresh(core, hook_runtime, trigger_thread, sender);
    Ok(())
}

// ---------------------------------------------------------------------------
// Snapshot (ShelfState parity for DesktopToolsSettings.tsx)

fn shortcut_state(chord: &Option<Shortcut>) -> Value {
    match chord {
        Some(shortcut) => json!({
            "shortcutLabel": label(shortcut),
            "shortcutIssue": Value::Null,
        }),
        None => json!({ "shortcutLabel": Value::Null, "shortcutIssue": Value::Null }),
    }
}

fn label(shortcut: &Shortcut) -> String {
    if let Some(button) = shortcut.mouse_button {
        return match button {
            0x05 => "鼠标侧键 1".into(),
            0x06 => "鼠标侧键 2".into(),
            other => format!("鼠标按键 {other}"),
        };
    }
    let mut parts: Vec<String> = Vec::new();
    if shortcut.modifiers & hotkeys::MOD_CONTROL != 0 {
        parts.push("Ctrl".into());
    }
    if shortcut.modifiers & hotkeys::MOD_ALT != 0 {
        parts.push("Alt".into());
    }
    if shortcut.modifiers & hotkeys::MOD_SHIFT != 0 {
        parts.push("Shift".into());
    }
    if shortcut.modifiers & hotkeys::MOD_WIN != 0 {
        parts.push("Win".into());
    }
    match crate::colorpicker::key_name(shortcut.key_code) {
        Some(name) => parts.push(name),
        None => parts.push(format!("VK {:#04X}", shortcut.key_code)),
    }
    parts.join("+")
}

pub fn snapshot(core: &ShelfCore) -> Value {
    let ready = core.store.is_some();
    let storage = core.store.as_ref().map(|store| store.used()).unwrap_or(0);
    let shelves: Vec<Value> = core
        .store
        .as_ref()
        .map(|store| {
            store
                .open_shelves()
                .iter()
                .map(|shelf| json!({ "id": shelf.id, "name": shelf.name }))
                .collect()
        })
        .unwrap_or_default();
    let rules = &core.collection.rules;
    let source = if rules.len() > 1 {
        "legacy".to_string()
    } else {
        rules.first().map(|rule| rule.kind.clone()).unwrap_or_else(|| "screenshots".into())
    };
    let path = core
        .collection
        .custom_path
        .clone()
        .or_else(|| rules.first().map(|rule| rule.path.clone()))
        .unwrap_or_default();
    let targets: Vec<&str> = rules.iter().map(|rule| rule.shelf.as_str()).collect();
    let target = if targets.len() > 1 && targets.windows(2).any(|pair| pair[0] != pair[1]) {
        "mixed".to_string()
    } else {
        rules.first().map(|rule| rule.shelf.clone()).unwrap_or_default()
    };
    let filters: Vec<&str> = rules.iter().map(|rule| rule.filter.as_str()).collect();
    let filter = if filters.len() > 1 && filters.windows(2).any(|pair| pair[0] != pair[1]) {
        "mixed".to_string()
    } else {
        rules.first().map(|rule| rule.filter.clone()).unwrap_or_else(|| "all".into())
    };
    let settings = &core.settings;
    json!({
        "enabled": settings.enabled,
        "ready": ready,
        "loading": core.loading,
        "keys": {
            "shelf": shortcut_state(&settings.keys.shelf),
            "clipboard": shortcut_state(&settings.keys.clipboard),
            "batch": shortcut_state(&settings.keys.batch),
        },
        "options": {
            "notch": settings.notch,
            "edge": settings.edge,
            "placement": settings.placement,
            "thumb": settings.thumb,
            "collapse": settings.collapse,
            "days": settings.days,
            "mb": settings.mb,
            "batchOp": settings.batch_op,
        },
        "accessibility": true,
        "storage": storage,
        "notice": core.notice,
        "shelves": shelves,
        "collection": {
            "enabled": core.collection.enabled,
            "source": source,
            "sources": rules.iter().map(|rule| rule.kind.clone()).collect::<Vec<String>>(),
            "path": path,
            "target": target,
            "filter": filter,
            "status": core.watcher.status(),
        },
    })
}

/// Rows for the floating panel (main loop reads the worker-owned store).
pub fn panel_items(core: &ShelfCore) -> (String, Vec<panel::PanelItem>, String) {
    let Some(store) = core.store.as_ref() else {
        return (String::new(), Vec::new(), core_notice(core));
    };
    let active = store.active_id().to_string();
    let Some(shelf) = store.shelves().iter().find(|shelf| shelf.id == active) else {
        return (String::new(), Vec::new(), String::new());
    };
    let items = shelf
        .items
        .iter()
        .map(|item| panel::PanelItem { id: item.id.clone(), kind: item.kind.clone(), title: item.title.clone(), bytes: item.bytes })
        .collect();
    (shelf.name.clone(), items, core.notice.clone())
}

impl ShelfCore {
    fn store_recorded(&mut self, action: &str, key_code: u16, modifiers: u64, mouse_button: Option<u16>) {
        let chord = Shortcut { key_code, modifiers, mouse_button };
        match action {
            "shelf" => self.settings.keys.shelf = Some(chord),
            "clipboard" => self.settings.keys.clipboard = Some(chord),
            _ => self.settings.keys.batch = Some(chord),
        }
    }
}

// ---------------------------------------------------------------------------
// QA entry (AIR_STUDIO_SHELF_QA=1): exercises store + settings persistence in
// an isolated directory and prints a report.

pub fn run_storage_qa(data_dir: &Path) -> i32 {
    let root = data_dir.join("shelf-qa");
    let _ = std::fs::remove_dir_all(&root);
    let mut lines: Vec<String> = Vec::new();
    let mut code = 0;
    let result = (|| -> Result<(), String> {
        let mut store = ShelfStore::open(&root, "QA 暂存台")?;
        let source = root.join("sample.txt");
        std::fs::write(&source, b"qa").map_err(|e| e.to_string())?;
        store.add(vec![Payload::Bytes("note.txt".into(), "text".into(), b"hello".into())])?;
        store.add(vec![Payload::Reference(source.clone())])?;
        let items = &store.shelves()[0].items;
        if items.len() != 2 {
            return Err("expected two items".into());
        }
        if store.used() < 4 {
            return Err("usage accounting missed the asset".into());
        }
        let resolved = store.item_path(&items[0])?;
        if !resolved.is_file() {
            return Err("asset missing".into());
        }
        store.remove(&[items[0].id.clone()])?;
        if store.shelves()[0].items.len() != 1 {
            return Err("remove failed".into());
        }
        let mut settings = ShelfSettings::default();
        settings.apply_option("edge", &json!("left"))?;
        settings.apply_option("days", &json!(30.0))?;
        let collection = CollectionSettings::default();
        settings::save(&root, &settings, &collection)?;
        let (reloaded, reloaded_collection) = settings::load(&root);
        if reloaded.edge != "left" || reloaded.days != 30.0 || reloaded_collection.enabled {
            return Err("settings round trip failed".into());
        }
        Ok(())
    })();
    match result {
        Ok(()) => lines.push("shelf storage qa: ok".into()),
        Err(message) => {
            lines.push(format!("shelf storage qa: FAILED — {message}"));
            code = 1;
        }
    }
    println!("{}", lines.join("\n"));
    code
}

// ---------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("shelf-mod-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn membership_requires_the_sidebar_feature() {
        let root = scratch("membership");
        std::fs::write(
            root.join("sidebar-features.json"),
            serde_json::to_vec(&json!({"features": ["desktop-shelf", "codex"]})).unwrap(),
        )
        .unwrap();
        assert!(membership(&root));
        std::fs::write(root.join("sidebar-features.json"), serde_json::to_vec(&json!({"features": ["codex"]})).unwrap()).unwrap();
        assert!(!membership(&root));
    }

    #[test]
    fn option_validation_covers_choices_and_ranges() {
        let mut settings = ShelfSettings::default();
        settings.apply_option("notch", &json!(false)).unwrap();
        assert!(!settings.notch);
        settings.apply_option("edge", &json!("left")).unwrap();
        assert_eq!(settings.edge, "left");
        settings.apply_option("edge", &json!("diagonal")).unwrap_err();
        settings.apply_option("days", &json!(365.0)).unwrap();
        settings.apply_option("days", &json!(400.0)).unwrap_err();
        settings.apply_option("mb", &json!(32.0)).unwrap();
        settings.apply_option("mb", &json!(8.0)).unwrap_err();
        settings.apply_option("batchOp", &json!("ai")).unwrap();
        settings.apply_option("batchOp", &json!("magic")).unwrap_err();
    }

    #[test]
    fn collection_rules_resolve_windows_folders() {
        let rule = settings::collection_rule("downloads", None, "shelf-id", "all").unwrap();
        assert!(rule.path.to_lowercase().contains("downloads"), "{}", rule.path);
        let rule = settings::collection_rule("screenshots", None, "shelf-id", "images").unwrap();
        assert!(!rule.path.is_empty());
        assert!(settings::collection_rule("custom", None, "x", "all").is_err(), "custom without a folder is missing");
        let rule = settings::collection_rule("custom", Some("C:\\tmp"), "x", "all").unwrap();
        assert_eq!(rule.path, "C:\\tmp");
    }

    #[test]
    fn snapshot_matches_the_settings_page_contract() {
        let root = scratch("snapshot");
        let mut core = ShelfCore {
            root: root.clone(),
            settings: ShelfSettings::default(),
            collection: CollectionSettings::default(),
            store: None,
            loading: false,
            load_failed: false,
            notice: String::new(),
            recording: None,
            added: true,
            panel_visible: false,
            watcher: Watcher::default(),
            trigger_config: String::new(),
            copied_ids: Vec::new(),
            server: None,
        };
        load_store(&mut core);
        let state = snapshot(&core);
        assert_eq!(state.get("enabled"), Some(&json!(false)));
        assert_eq!(state.get("ready"), Some(&json!(true)));
        assert!(state.get("keys").and_then(|keys| keys.get("shelf")).is_some());
        assert_eq!(state.get("accessibility"), Some(&json!(true)));
        let collection = state.get("collection").unwrap();
        assert_eq!(collection.get("status"), Some(&json!("off")));
        assert_eq!(collection.get("source"), Some(&json!("screenshots")));
        assert!(state.get("shelves").and_then(Value::as_array).unwrap().len() >= 1);
    }

    #[test]
    fn panel_items_mirror_the_active_shelf() {
        let root = scratch("panel");
        let mut core = ShelfCore {
            root: root.clone(),
            settings: ShelfSettings::default(),
            collection: CollectionSettings::default(),
            store: None,
            loading: false,
            load_failed: false,
            notice: String::new(),
            recording: None,
            added: true,
            panel_visible: false,
            watcher: Watcher::default(),
            trigger_config: String::new(),
            copied_ids: Vec::new(),
            server: None,
        };
        load_store(&mut core);
        core.store.as_mut().unwrap().add(vec![Payload::Bytes("hello.txt".into(), "text".into(), b"hi".into())]).unwrap();
        let (name, items, notice) = panel_items(&core);
        assert_eq!(name, "我的暂存台");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "hello.txt");
        assert!(notice.is_empty());
    }
}
