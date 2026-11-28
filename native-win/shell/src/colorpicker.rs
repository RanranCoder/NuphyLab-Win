// Color Picker (Windows port of LabColorPicker + ColorPickerNotice, scoped to
// the Windows input model): a DXGI-backed magnifier loupe samples the pixel
// under the pointer, the HEX color lands in the clipboard, a top notice strip
// confirms the copy, and an optional global shortcut (keyboard chord or mouse
// side button) starts a pick anywhere. Windows degradations versus the Mac
// feature: the magnifier is our own topmost window (no system sampler), the
// pick needs one click (macOS NSColorSampler semantics), and the "needs
// access" state never applies (no screen-capture permission on Windows).
//
// storage/data layout keeps the Mac shape: color-picker.json
// {enabled, shortcuts:[{keyCode,modifiers,mouseButton?}]} with Windows VK +
// MOD_* encoding (RegisterHotkey bits: alt=1, control=2, shift=4).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::pocket::clipboard;
use crate::voiceinput;
use crate::voiceinput::hotkeys::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};
use crate::worker::WorkerLog;
use crate::UserEvent;

pub mod hotkeys;
pub mod loupe;

const RECORD_TIMEOUT: Duration = Duration::from_secs(15);

pub enum Op {
    Ipc { id: i64, values: Value },
    /// Hook decisions.
    HotkeyPick,
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
    RecordTimeout { session: String },
    /// Loupe gestures (main thread → worker).
    SampleConfirm { hex: String },
    SampleCancel,
}

#[derive(Clone)]
pub struct PickerHandle {
    sender: Sender<Op>,
}

impl PickerHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
    }

    pub fn sender(&self) -> Sender<Op> {
        self.sender.clone()
    }
}

/// Everything main needs to wire the module: the bridge worker handle and the
/// hook runtime for hotkeys::PickerHook.
pub struct PickerRuntime {
    pub handle: PickerHandle,
    pub hook_runtime: Arc<Mutex<hotkeys::PickerHookRuntime>>,
}

struct Shortcut {
    key_code: u16,
    modifiers: u64,
    mouse_button: Option<u16>,
}

/// "#RRGGBB" from sampled sRGB channels (LabColorPicker.hex parity).
pub fn srgb_hex(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

impl Shortcut {
    fn from_json(value: &Value) -> Option<Shortcut> {
        let key_code = value.get("keyCode").and_then(Value::as_u64)? as u16;
        let modifiers = value.get("modifiers").and_then(Value::as_u64).unwrap_or(0);
        let mouse_button = value.get("mouseButton").and_then(Value::as_u64).map(|b| b as u16);
        // R31 stored an ordered list; the last entry wins (LabColorPicker).
        Some(Shortcut { key_code, modifiers, mouse_button })
    }

    fn to_json(&self) -> Value {
        let mut value = json!({ "keyCode": self.key_code, "modifiers": self.modifiers });
        if let Some(button) = self.mouse_button {
            value["mouseButton"] = json!(button);
        }
        value
    }

    /// Human label (voice-input shortcut label parity).
    fn label(&self) -> String {
        if let Some(button) = self.mouse_button {
            return match button {
                0x05 => "鼠标侧键 1".into(),
                0x06 => "鼠标侧键 2".into(),
                other => format!("鼠标按键 {other}"),
            };
        }
        let mut parts: Vec<String> = Vec::new();
        if self.modifiers & MOD_CONTROL != 0 {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers & MOD_ALT != 0 {
            parts.push("Alt".to_string());
        }
        if self.modifiers & MOD_SHIFT != 0 {
            parts.push("Shift".to_string());
        }
        if let Some(name) = key_name(self.key_code) {
            parts.push(name);
        } else {
            parts.push(format!("VK {:#04X}", self.key_code));
        }
        parts.join("+")
    }
}

/// Readable names for the common shortcut keys (voiceinput label parity:
/// Ctrl/Alt/Shift bilingual, printable letters/digits direct). Shared with
/// the voice-control shortcut labels.
pub fn key_name(vk: u16) -> Option<String> {
    match vk {
        0x08 => Some("Backspace".into()),
        0x09 => Some("Tab".into()),
        0x0D => Some("Enter".into()),
        0x10..=0x12 => None, // bare modifiers never form shortcuts
        0x14 => Some("Caps Lock".into()),
        0x1B => Some("Esc".into()),
        0x20 => Some("Space".into()),
        0x21 => Some("Page Up".into()),
        0x22 => Some("Page Down".into()),
        0x23 => Some("End".into()),
        0x24 => Some("Home".into()),
        0x25 => Some("←".into()),
        0x26 => Some("↑".into()),
        0x27 => Some("→".into()),
        0x28 => Some("↓".into()),
        0x2D => Some("Insert".into()),
        0x2E => Some("Delete".into()),
        0x30..=0x39 => Some((b'0' + (vk - 0x30) as u8) as char).map(|c| c.to_string()),
        0x41..=0x5A => Some((b'A' + (vk - 0x41) as u8) as char).map(|c| c.to_string()),
        0x60..=0x69 => Some(format!("Num {}", vk - 0x60)),
        0x70..=0x87 => Some(format!("F{}", vk - 0x6F)),
        0xA0..=0xA5 | 0x5B | 0x5C => None,
        0xBA => Some(";".into()),
        0xBB => Some("=".into()),
        0xBC => Some(",".into()),
        0xBD => Some("-".into()),
        0xBE => Some(".".into()),
        0xBF => Some("/".into()),
        0xC0 => Some("`".into()),
        0xDB => Some("[".into()),
        0xDC => Some("\\".into()),
        0xDD => Some("]".into()),
        0xDE => Some("'".into()),
        _ => None,
    }
}

struct PickerCore {
    root: PathBuf,
    enabled: bool,
    shortcut: Option<Shortcut>,
    read_error: Option<String>,
}

impl PickerCore {
    fn open(data_dir: &Path) -> PickerCore {
        let root = data_dir.to_path_buf();
        let mut core = PickerCore { root, enabled: false, shortcut: None, read_error: None };
        let Ok(text) = std::fs::read_to_string(core.root.join("color-picker.json")) else {
            return core;
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => {
                core.enabled = value.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                core.shortcut = value
                    .get("shortcuts")
                    .and_then(Value::as_array)
                    .and_then(|items| items.last())
                    .and_then(Shortcut::from_json);
            }
            Err(error) => core.read_error = Some(error.to_string()),
        }
        core
    }

    fn save(&self) -> Result<(), String> {
        let body = json!({
            "enabled": self.enabled,
            "shortcuts": self.shortcut.as_ref().map(|s| vec![s.to_json()]).unwrap_or_default(),
        });
        let bytes = serde_json::to_vec_pretty(&body).map_err(|e| e.to_string())?;
        let target = self.root.join("color-picker.json");
        let temporary = self.root.join(".color-picker.tmp");
        std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&temporary, &target).map_err(|e| e.to_string())
    }
}

struct PickerState {
    core: PickerCore,
    sampling: bool,
    recording: Option<String>, // session id while a shortcut is being recorded
    last_record_reply: Option<i64>,
    copy_error: Option<String>,
    english: bool,
}

impl PickerState {
    /// Whether the color-picker sidebar feature is enabled (Mac membership
    /// parity; the server owns the sidebar list).
    fn membership(&self) -> bool {
        let Ok(text) = std::fs::read_to_string(self.core.root.join("sidebar-features.json")) else {
            return false;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else { return false };
        value
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_str).any(|id| id == "color-picker"))
            .unwrap_or(false)
    }

    fn hook_ready(&self) -> bool {
        self.membership() && self.core.enabled && self.core.shortcut.is_some()
    }

    fn issue(&self) -> Option<String> {
        self.core.read_error.clone().or_else(|| self.copy_error.clone())
    }

    fn snapshot(&self) -> Value {
        let mut value = json!({
            "enabled": self.hook_ready() && self.core.enabled,
            "sampling": self.sampling,
            "needsAccess": false,
            "issue": self.issue(),
        });
        if let Some(shortcut) = &self.core.shortcut {
            value["shortcutLabel"] = json!(shortcut.label());
        }
        value
    }

    /// Applies the current settings/phase to the hook runtime.
    fn sync_hook(&self, hook: &Arc<Mutex<hotkeys::PickerHookRuntime>>) {
        let mut runtime = hook.lock().unwrap();
        let ready = self.hook_ready();
        runtime.enabled = ready && !self.sampling && self.recording.is_none();
        if let Some(shortcut) = &self.core.shortcut {
            if shortcut.mouse_button.is_some() {
                runtime.mouse_button = shortcut.mouse_button;
                runtime.mouse_modifiers = shortcut.modifiers;
            } else {
                runtime.key_vk = Some(shortcut.key_code);
                runtime.key_modifiers = shortcut.modifiers;
            }
        } else {
            runtime.key_vk = None;
            runtime.mouse_button = None;
        }
        runtime.recording = self.recording.is_some();
        if !ready {
            runtime.key_vk = None;
            runtime.mouse_button = None;
            runtime.recording = false;
        }
    }
}

/// Bumped whenever a pick starts or ends; the notice auto-hide thread stops
/// when the epoch it saw no longer matches.
static NOTICE_EPOCH: AtomicU64 = AtomicU64::new(0);

pub fn spawn(
    data_dir: &Path,
    log: Arc<WorkerLog>,
    proxy: EventLoopProxy<UserEvent>,
    conflicts: Arc<voiceinput::ConflictContext>,
) -> PickerRuntime {
    let core = PickerState {
        core: PickerCore::open(data_dir),
        sampling: false,
        recording: None,
        last_record_reply: None,
        copy_error: None,
        english: false,
    };
    let hook_runtime = Arc::new(Mutex::new(hotkeys::PickerHookRuntime::new()));
    {
        let mut runtime = hook_runtime.lock().unwrap();
        runtime.hook_active = true;
    }
    core.sync_hook(&hook_runtime);
    let (sender, receiver) = channel::<Op>();
    let handle = PickerHandle { sender };
    let worker_hook = hook_runtime.clone();
    let worker_handle = handle.clone();
    std::thread::Builder::new()
        .name("colorpicker-worker".into())
        .spawn(move || worker_loop(core, worker_handle.sender(), worker_hook, receiver, log, proxy, conflicts))
        .expect("colorpicker worker thread");
    PickerRuntime { handle, hook_runtime }
}

fn worker_loop(
    mut core: PickerState,
    _ops: Sender<Op>,
    hook: Arc<Mutex<hotkeys::PickerHookRuntime>>,
    receiver: Receiver<Op>,
    _log: Arc<WorkerLog>,
    proxy: EventLoopProxy<UserEvent>,
    conflicts: Arc<voiceinput::ConflictContext>,
) {
    while let Ok(op) = receiver.recv() {
        match op {
            Op::Ipc { id, values } => {
                if let Some(language) = values.get("language").and_then(Value::as_str) {
                    core.english = language == "en";
                }
                // None means the reply comes later (shortcut recording).
                let outcome = handle_ipc(&mut core, id, &values, &hook, &proxy, &conflicts);
                if let Some((ok, payload, error)) = outcome {
                    let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
                }
            }
            Op::HotkeyPick => {
                // Re-check readiness: the hook may fire after the shortcut was
                // cleared or the feature disabled.
                if core.hook_ready() && !core.sampling {
                    start_sampling(&mut core, &hook, &proxy);
                }
            }
            Op::Recorded { key_code, modifiers, mouse_button } => {
                let Some(session) = core.recording.clone() else { continue };
                core.recording = None;
                core.sync_hook(&hook);
                finish_recording(&mut core, &hook, &proxy, &conflicts, session, key_code, modifiers, mouse_button);
            }
            Op::RecordTimeout { session } => {
                let active = core.recording.as_ref().is_some_and(|current| *current == session);
                if active {
                    core.recording = None;
                    core.sync_hook(&hook);
                    let reply_id = core.last_record_reply.take().unwrap_or(0);
                    let _ = proxy.send_event(UserEvent::BridgeReply {
                        id: reply_id,
                        ok: false,
                        payload: None,
                        error: Some("录制超时，请点击快捷键后重试。".into()),
                    });
                    let _ = proxy.send_event(UserEvent::ColorPickerChanged);
                }
            }
            Op::SampleConfirm { hex } => {
                if !core.sampling {
                    continue;
                }
                core.sampling = false;
                NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst);
                core.sync_hook(&hook);
                let _ = proxy.send_event(UserEvent::ColorPickerOverlay { show: false });
                match clipboard::write_clipboard(&clipboard::WritePayload::Text { text: hex.clone() }, false) {
                    Ok(()) => {
                        core.copy_error = None;
                        // Top notice strip confirms the copy for 1.5 s (the
                        // hide thread exits when the epoch moves on).
                        let _ = proxy.send_event(UserEvent::ColorPickerNotice { show: true, hex, english: core.english });
                        let epoch = NOTICE_EPOCH.load(Ordering::SeqCst);
                        let notice_proxy = proxy.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(1500));
                            if NOTICE_EPOCH.load(Ordering::SeqCst) == epoch {
                                let _ = notice_proxy.send_event(UserEvent::ColorPickerNotice {
                                    show: false,
                                    hex: String::new(),
                                    english: false,
                                });
                            }
                        });
                    }
                    Err(message) => {
                        core.copy_error = Some(message);
                    }
                }
                let _ = proxy.send_event(UserEvent::ColorPickerChanged);
            }
            Op::SampleCancel => {
                if core.sampling {
                    core.sampling = false;
                    NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst);
                    core.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::ColorPickerOverlay { show: false });
                    let _ = proxy.send_event(UserEvent::ColorPickerChanged);
                }
            }
        }
    }
}

fn start_sampling(core: &mut PickerState, hook: &Arc<Mutex<hotkeys::PickerHookRuntime>>, proxy: &EventLoopProxy<UserEvent>) {
    core.copy_error = None;
    core.sampling = true;
    NOTICE_EPOCH.fetch_add(1, Ordering::SeqCst);
    core.sync_hook(hook);
    let _ = proxy.send_event(UserEvent::ColorPickerOverlay { show: true });
    let _ = proxy.send_event(UserEvent::ColorPickerChanged);
}

fn finish_recording(
    core: &mut PickerState,
    hook: &Arc<Mutex<hotkeys::PickerHookRuntime>>,
    proxy: &EventLoopProxy<UserEvent>,
    conflicts: &Arc<voiceinput::ConflictContext>,
    _session: String,
    key_code: u16,
    modifiers: u64,
    mouse_button: Option<u16>,
) {
    let reply_id = core.last_record_reply.take().unwrap_or(0);
    let ai_message = "此快捷键已用于 AI 助手，请更换取色快捷键。";
    let selection_message = "此快捷键已用于智能框选，请更换其中一个快捷键。";
    let outcome = (|| -> Result<(), String> {
        crate::voiceinput::settings::valid_shortcut(key_code, modifiers, mouse_button.map(|button| button as u32))?;
        voiceinput::chord_conflict(key_code, modifiers, mouse_button, conflicts, ai_message, selection_message)
            .map_or(Ok(()), Err)?;
        core.core.shortcut = Some(Shortcut { key_code, modifiers, mouse_button });
        core.core.save()?;
        core.sync_hook(hook);
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            let _ = proxy.send_event(UserEvent::BridgeReply {
                id: reply_id,
                ok: true,
                payload: Some(core.snapshot().to_string()),
                error: None,
            });
        }
        Err(message) => {
            let _ = proxy.send_event(UserEvent::BridgeReply { id: reply_id, ok: false, payload: None, error: Some(message) });
        }
    }
    let _ = proxy.send_event(UserEvent::ColorPickerChanged);
}

fn handle_ipc(
    core: &mut PickerState,
    id: i64,
    values: &Value,
    hook: &Arc<Mutex<hotkeys::PickerHookRuntime>>,
    proxy: &EventLoopProxy<UserEvent>,
    _conflicts: &Arc<voiceinput::ConflictContext>,
) -> Option<(bool, Option<String>, Option<String>)> {
    let op = values.get("op").and_then(Value::as_str).unwrap_or_default().to_string();
    if !core.membership() {
        return Some((false, None, Some("请先在功能中心添加取色器。".into())));
    }
    match op.as_str() {
        "state" => Some((true, Some(core.snapshot().to_string()), None)),
        "cancelRecording" => {
            if core.recording.take().is_some() {
                core.last_record_reply = None;
                core.sync_hook(hook);
                let _ = proxy.send_event(UserEvent::ColorPickerChanged);
            }
            Some((true, Some(core.snapshot().to_string()), None))
        }
        _ if core.sampling || core.recording.is_some() => {
            Some((false, None, Some("请先完成当前取色或按键录制。".into())))
        }
        "pick" => {
            start_sampling(core, hook, proxy);
            Some((true, Some(core.snapshot().to_string()), None))
        }
        "enable" => {
            let Some(enabled) = values.get("enabled").and_then(Value::as_bool) else {
                return Some((false, None, Some("无效的开关状态。".into())));
            };
            core.core.enabled = enabled;
            match core.core.save() {
                Ok(()) => {
                    core.sync_hook(hook);
                    Some((true, Some(core.snapshot().to_string()), None))
                }
                Err(error) => Some((false, None, Some(error))),
            }
        }
        "remove" => {
            core.core.shortcut = None;
            match core.core.save() {
                Ok(()) => {
                    core.sync_hook(hook);
                    Some((true, Some(core.snapshot().to_string()), None))
                }
                Err(error) => Some((false, None, Some(error))),
            }
        }
        "record" => {
            let session = crate::pocket::store::uuid_v4();
            core.recording = Some(session.clone());
            core.last_record_reply = Some(id);
            core.sync_hook(hook);
            let _ = proxy.send_event(UserEvent::ColorPickerChanged);
            // The watcher answers the deferred bridge reply (or the timeout op
            // reports the failure with the stashed id).
            let watcher = proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(RECORD_TIMEOUT);
                let _ = watcher.send_event(UserEvent::ColorPickerRecordTimeout { session });
            });
            None
        }
        _ => Some((false, None, Some("未知操作。".into()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_round_trips_through_the_mac_file_shape() {
        let chord = Shortcut { key_code: 0x43, modifiers: MOD_ALT | MOD_SHIFT, mouse_button: None };
        let json = json!({ "enabled": true, "shortcuts": [chord.to_json()] });
        let parsed = json.get("shortcuts").and_then(Value::as_array).unwrap()[0].clone();
        let restored = Shortcut::from_json(&parsed).unwrap();
        assert_eq!(restored.key_code, 0x43);
        assert_eq!(restored.modifiers, MOD_ALT | MOD_SHIFT);
        assert!(restored.mouse_button.is_none());
        // Mouse side buttons keep their field; the last entry wins.
        let list = Shortcut::from_json(&json!({ "keyCode": 1, "modifiers": 0, "mouseButton": 0x06 })).unwrap();
        assert_eq!(list.mouse_button, Some(0x06));
    }

    #[test]
    fn labels_read_like_the_voice_input_labels() {
        let chord = Shortcut { key_code: 0x43, modifiers: MOD_CONTROL | MOD_ALT | MOD_SHIFT, mouse_button: None };
        assert_eq!(chord.label(), "Ctrl+Alt+Shift+C");
        let side = Shortcut { key_code: 0, modifiers: 0, mouse_button: Some(0x05) };
        assert_eq!(side.label(), "鼠标侧键 1");
        let unknown = Shortcut { key_code: 0xD1, modifiers: 0, mouse_button: None };
        assert_eq!(unknown.label(), "VK 0xD1");
    }

    #[test]
    fn key_names_cover_the_common_shortcut_keys() {
        assert_eq!(key_name(0x43).as_deref(), Some("C"));
        assert_eq!(key_name(0x24).as_deref(), Some("Home"));
        assert_eq!(key_name(0x70).as_deref(), Some("F1"));
        assert_eq!(key_name(0x1B).as_deref(), Some("Esc"));
        assert_eq!(key_name(0x10), None, "bare modifiers never label");
    }

    #[test]
    fn core_storage_round_trips_and_ignores_corrupt_files() {
        let root = std::env::temp_dir().join("colorpicker-test-roundtrip");
        let _ = std::fs::create_dir_all(&root);
        let target = root.join("color-picker.json");
        std::fs::write(&target, r#"{"enabled":true,"shortcuts":[{"keyCode":75,"modifiers":3}]}"#).unwrap();
        let core = PickerCore::open(&root);
        assert!(core.enabled);
        assert_eq!(core.shortcut.as_ref().map(|s| s.key_code), Some(75));
        assert!(core.save().is_ok());
        std::fs::write(&target, "not json").unwrap();
        let broken = PickerCore::open(&root);
        assert!(broken.read_error.is_some());
        assert!(!broken.enabled);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn snapshots_match_the_settings_page_contract() {
        let mut core = PickerState {
            core: PickerCore {
                root: std::env::temp_dir().join("colorpicker-test-snapshot"),
                enabled: true,
                shortcut: Some(Shortcut { key_code: 0x43, modifiers: MOD_ALT, mouse_button: None }),
                read_error: None,
            },
            sampling: true,
            recording: None,
            last_record_reply: None,
            copy_error: None,
            english: false,
        };
        let snapshot = core.snapshot();
        assert_eq!(snapshot["sampling"], true);
        assert_eq!(snapshot["needsAccess"], false);
        assert_eq!(snapshot["shortcutLabel"], "Alt+C");
        core.copy_error = Some("未能复制色号，请重新取色。".into());
        assert_eq!(core.snapshot()["issue"], "未能复制色号，请重新取色。");
    }

    #[test]
    fn srgb_hex_matches_the_mac_formatting() {
        assert_eq!(srgb_hex(0, 0, 0), "#000000");
        assert_eq!(srgb_hex(255, 255, 255), "#FFFFFF");
        assert_eq!(srgb_hex(18, 52, 86), "#123456");
    }
}
