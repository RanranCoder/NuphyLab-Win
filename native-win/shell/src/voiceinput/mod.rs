// Voice Input (Windows port of native/voice-input): settings store, Windows
// Credential Manager keys, WASAPI recording, transcription/refinement API
// calls, clipboard insertion and the bridge ops answered from a dedicated
// worker thread. The JSON shapes follow the macOS implementation so runtime
// diagnostics and the settings file stay portable.
pub mod api;
pub mod capture;
pub mod hotkeys;
pub mod insertion;
pub mod settings;

use capture::CaptureHandle;
use hotkeys::VoiceHookRuntime;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::worker::WorkerLog;
use crate::{UserEvent, win};
use settings::{VoiceSettings, CREDENTIAL_SERVICE};

const SHORTCUT_RECORD_TIMEOUT: Duration = Duration::from_secs(15);
const INPUT_TEST_DELAY: Duration = Duration::from_secs(5);
/// Level-meter cadence while a recording is live (the UI repaints from the
/// pushed `nuphylab:voice-input-state` events).
const STATE_PUSH_INTERVAL: Duration = Duration::from_millis(250);

/// Messages the voice-input worker understands.
pub enum Op {
    Ipc { id: i64, values: Value },
    HotkeyToggle,
    /// Esc: end the shortcut recording, or cancel a pending session.
    HotkeyCancel,
    /// Shortcut capture finished (Win semantics: VK/MOD flags, optional side button).
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
    /// The shortcut-recording watchdog fired.
    RecordTimeout,
    /// The 5-second input-test timer fired.
    InputTestFire { generation: u64 },
    /// The capture thread finished with 16 kHz mono samples or an error.
    CaptureDone { generation: u64, samples: Option<Vec<f32>> },
}

#[derive(Clone)]
pub struct VoiceHandle {
    sender: Sender<Op>,
}

impl VoiceHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
    }

    /// The raw channel for the hook threads (SelectionHandle.sender parity).
    pub fn sender(&self) -> Sender<Op> {
        self.sender.clone()
    }
}

pub struct VoiceCore {
    pub root: PathBuf,
    pub settings: VoiceSettings,
    pub load_issue: String,
    pub enabled: bool,
    pub feature_added: bool,
    pub phase: String,
    pub message: String,
    pub raw_text: String,
    pub cleaned_text: String,
    pub delivery: String,
    pub timings: Value,
    pub generation: u64,
    pub ui_ready: bool,
    pub shortcut_recording: bool,
    pub input_test_armed: bool,
    pub insertion_status: String,
    pub asr_route: String,
    pub save_outcome: Option<bool>,
    pub dictionary_save_outcome: Option<bool>,
    pub prompt_save_outcome: Option<bool>,
    pub microphone_save_outcome: Option<bool>,
    pub shortcut_save_outcome: Option<bool>,
    pub key_status_reply: Option<Value>,
    pub service_presets: Value,
    pub default_cleanup_prompt: String,
    pub capture: Option<CaptureHandle>,
}

impl VoiceCore {
    fn open(data_dir: &Path) -> VoiceCore {
        let root = data_dir.join("voice-input");
        let _ = std::fs::create_dir_all(&root);
        let mut load_issue = String::new();
        let settings = match std::fs::read_to_string(root.join("settings.json")) {
            Ok(text) => {
                if text.len() > 262144 {
                    load_issue = "语音输入设置文件过大。".into();
                    VoiceSettings::default()
                } else {
                    match serde_json::from_str::<VoiceSettings>(&text) {
                        Ok(saved) => saved.validated().unwrap_or(saved),
                        Err(error) => {
                            load_issue = format!("语音输入设置无法读取：{error}");
                            VoiceSettings::default()
                        }
                    }
                }
            }
            Err(_) => VoiceSettings::default(),
        };
        let enabled = std::fs::read_to_string(root.join("enabled")).map(|s| s.trim() == "true").unwrap_or(false);
        let default_cleanup_prompt = std::fs::read_to_string(crate::voice_default_cleanup_prompt_path())
            .unwrap_or_default();
        let service_presets = std::fs::read_to_string(crate::voice_service_presets_path())
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Array(Vec::new()));
        VoiceCore {
            root,
            settings,
            load_issue,
            enabled,
            feature_added: true,
            phase: "idle".into(),
            message: "已就绪".into(),
            raw_text: String::new(),
            cleaned_text: String::new(),
            delivery: String::new(),
            timings: json!({}),
            generation: 0,
            ui_ready: false,
            shortcut_recording: false,
            input_test_armed: false,
            insertion_status: String::new(),
            asr_route: "file".into(),
            save_outcome: None,
            dictionary_save_outcome: None,
            prompt_save_outcome: None,
            microphone_save_outcome: None,
            shortcut_save_outcome: None,
            key_status_reply: None,
            service_presets,
            default_cleanup_prompt,
            capture: None,
        }
    }

    fn save_settings_file(&self, value: &VoiceSettings) -> Result<(), String> {
        let validated = value.validated()?;
        let body = serde_json::to_vec_pretty(&validated).map_err(|e| e.to_string())?;
        if body.len() > 262144 {
            return Err("语音输入设置文件过大。".into());
        }
        let target = self.root.join("settings.json");
        let temporary = self.root.join(".settings.tmp");
        std::fs::write(&temporary, &body).map_err(|e| format!("保存失败，原有内容未改变：{e}"))?;
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&temporary, &target).map_err(|e| format!("保存失败，原有内容未改变：{e}"))
    }

    fn write_enabled(&self, enabled: bool) -> Result<(), String> {
        let target = self.root.join("enabled");
        let temporary = self.root.join(".enabled.tmp");
        std::fs::write(&temporary, if enabled { "true" } else { "false" }).map_err(|e| e.to_string())?;
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&temporary, &target).map_err(|e| e.to_string())
    }
}

pub type SharedCore = Arc<Mutex<VoiceCore>>;

/// Conflict sources for shortcut validation, handed in from main: the smart
/// selection chord and the codex slot bindings (VoiceConflictPolicy parity).
pub struct ConflictContext {
    pub selection: crate::selection::SharedCore,
    pub hotkeys: crate::hotkey::SharedHotkeys,
}

/// Everything main needs to wire the module: the bridge worker handle, the
/// shared snapshot state and the hook runtime for hotkeys::VoiceHook.
pub struct VoiceRuntime {
    pub handle: VoiceHandle,
    pub core: SharedCore,
    pub hook_runtime: Arc<Mutex<VoiceHookRuntime>>,
}

/// Spawns the voice-input worker. The hotkey hooks live in hotkeys::VoiceHook
/// and forward decisions into the same channel.
pub fn spawn(data_dir: &Path, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>, conflicts: Arc<ConflictContext>) -> VoiceRuntime {
    let core: SharedCore = Arc::new(Mutex::new(VoiceCore::open(data_dir)));
    let (sender, receiver) = channel::<Op>();
    let handle = VoiceHandle { sender };
    let hook_runtime = Arc::new(Mutex::new(VoiceHookRuntime::new()));
    let worker_core = core.clone();
    let worker_handle = handle.clone();
    let worker_hook = hook_runtime.clone();
    std::thread::Builder::new()
        .name("voice-worker".into())
        .spawn(move || worker_loop(worker_core, worker_handle, worker_hook, receiver, log, proxy, conflicts))
        .expect("voice worker thread");
    VoiceRuntime { handle, core, hook_runtime }
}

/// Public snapshot builder for the main thread's VoiceStateChanged handler.
pub fn state_snapshot(core: &SharedCore) -> Value {
    snapshot(core)
}

/// Mirrors the Mac controller's `emit()`: the page receives the fresh state
/// through a `nuphylab:voice-input-state` CustomEvent (main builds the
/// payload from the shared core when the event lands on the UI thread).
fn emit_state(proxy: &EventLoopProxy<UserEvent>) {
    let _ = proxy.send_event(UserEvent::VoiceStateChanged);
}

/// Applies the current settings/phase to the hook runtime (configureHotkey
/// parity): enable gate, both shortcut forms and the Esc-cancel gate.
fn sync_hook_config(core: &SharedCore, hook: &Arc<Mutex<VoiceHookRuntime>>) {
    let guard = core.lock().unwrap();
    let cancellable = matches!(guard.phase.as_str(), "starting" | "recording" | "pending") || guard.input_test_armed;
    let mut runtime = hook.lock().unwrap();
    runtime.enabled = guard.enabled && guard.feature_added && runtime.hook_active;
    runtime.key_vk = Some(guard.settings.shortcut_key_code);
    runtime.key_modifiers = guard.settings.shortcut_modifiers;
    runtime.mouse_button = guard.settings.shortcut_mouse_button.map(|button| button as u16);
    runtime.mouse_modifiers = guard.settings.shortcut_mouse_modifiers.unwrap_or(0);
    runtime.cancel_enabled = cancellable && runtime.enabled;
}

fn worker_loop(
    core: SharedCore,
    handle: VoiceHandle,
    hook_runtime: Arc<Mutex<VoiceHookRuntime>>,
    receiver: Receiver<Op>,
    log: Arc<WorkerLog>,
    proxy: EventLoopProxy<UserEvent>,
    conflicts: Arc<ConflictContext>,
) {
    // Startup sync so a stored enabled flag takes effect without a page visit.
    sync_hook_config(&core, &hook_runtime);
    loop {
        let op = match receiver.recv_timeout(STATE_PUSH_INTERVAL) {
            Ok(op) => op,
            Err(RecvTimeoutError::Timeout) => {
                // Live level meter: push state while recording, quietly idle
                // otherwise.
                let recording = core.lock().map(|guard| guard.phase == "recording").unwrap_or(false);
                if recording {
                    emit_state(&proxy);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match op {
            Op::Ipc { id, values } => {
                let action = values.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
                let reply = handle_action(&core, &action, &values, &log, &handle, &hook_runtime, &conflicts);
                sync_hook_config(&core, &hook_runtime);
                // The promise resolve and the pushed event both carry the full
                // state snapshot (reply contract + emit() parity).
                let payload = snapshot(&core).to_string();
                let _ = proxy.send_event(UserEvent::BridgeReply { id, ok: reply.is_none(), payload: Some(payload), error: reply.clone() });
                emit_state(&proxy);
                log.append(format!("voice action={action} ok={}\n", reply.is_none()).as_bytes());
            }
            Op::HotkeyToggle => {
                let guard = core.lock().unwrap();
                let phase = guard.phase.clone();
                let enabled = guard.enabled;
                let busy = matches!(phase.as_str(), "starting" | "recording" | "transcribing" | "cleaning" | "inserting" | "pending");
                drop(guard);
                if !enabled {
                    continue;
                }
                match phase.as_str() {
                    "recording" => finish_recording(&core),
                    "pending" => insert_pending(&core),
                    _ if !busy => start_recording(&core, &handle),
                    _ => {}
                }
                sync_hook_config(&core, &hook_runtime);
                emit_state(&proxy);
            }
            Op::HotkeyCancel => {
                let recording = core.lock().map(|guard| guard.shortcut_recording).unwrap_or(false);
                if recording {
                    end_shortcut_recording(&core, &hook_runtime);
                } else {
                    cancel(&core);
                }
                sync_hook_config(&core, &hook_runtime);
                emit_state(&proxy);
            }
            Op::Recorded { key_code, modifiers, mouse_button } => {
                // The settings encoding keeps mouse buttons as u32 (VK value).
                apply_shortcut(&core, &hook_runtime, key_code, modifiers, mouse_button.map(|button| button as u32), &conflicts);
                sync_hook_config(&core, &hook_runtime);
                emit_state(&proxy);
            }
            Op::RecordTimeout => {
                if core.lock().unwrap().shortcut_recording {
                    end_shortcut_recording(&core, &hook_runtime);
                    emit_state(&proxy);
                }
            }
            Op::InputTestFire { generation } => {
                input_test_fire(&core, generation);
                sync_hook_config(&core, &hook_runtime);
                emit_state(&proxy);
            }
            Op::CaptureDone { generation, samples } => {
                complete_session(&core, generation, samples, &log);
                sync_hook_config(&core, &hook_runtime);
                emit_state(&proxy);
            }
        }
    }
}

/// Ends a shortcut-recording session (Esc handled by the hook, watchdog here).
fn end_shortcut_recording(core: &SharedCore, hook_runtime: &Arc<Mutex<VoiceHookRuntime>>) {
    if let Ok(mut guard) = core.lock() {
        guard.shortcut_recording = false;
    }
    if let Ok(mut runtime) = hook_runtime.lock() {
        runtime.recording = false;
    }
}

/// The 5-second insertion test (armInputTest parity): pastes the fixed test
/// string, no recording and no API calls.
fn input_test_fire(core: &SharedCore, generation: u64) {
    let mut guard = core.lock().unwrap();
    let stale = generation != guard.generation || !guard.input_test_armed;
    let busy = matches!(guard.phase.as_str(), "starting" | "recording" | "transcribing" | "cleaning" | "inserting" | "pending");
    if stale || busy {
        return;
    }
    guard.input_test_armed = false;
    guard.phase = "inserting".into();
    guard.message = "正在自动输入…".into();
    drop(guard);
    let result = insertion::insert("语音输入测试");
    if let Ok(mut guard) = core.lock() {
        guard.delivery = result.message().to_string();
        guard.phase = "idle".into();
        guard.message = match result {
            insertion::InsertResult::Dispatched => "输入测试完成。".into(),
            insertion::InsertResult::Copied => "文字已复制，请在输入框按 Ctrl+V 检查。".into(),
        };
    }
}

/// Every mutation owns its result, and every reply carries the full state
/// snapshot (Mac controller message contract).
fn handle_action(
    core: &SharedCore,
    action: &str,
    body: &Value,
    log: &Arc<WorkerLog>,
    handle: &VoiceHandle,
    hook_runtime: &Arc<Mutex<VoiceHookRuntime>>,
    conflicts: &Arc<ConflictContext>,
) -> Option<String> {
    let mut guard = core.lock().unwrap();
    if guard.load_issue.contains("无法读取") {
        return Some(guard.load_issue.clone());
    }
    let busy = matches!(guard.phase.as_str(), "starting" | "recording" | "transcribing" | "cleaning" | "inserting" | "pending");
    match action {
        "ready" | "status" => {
            guard.ui_ready = true;
            None
        }
        "enabled" => {
            let value = body.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            if !busy && guard.phase != "pending" {
                match guard.write_enabled(value) {
                    Ok(()) => guard.enabled = value && guard.feature_added,
                    Err(error) => guard.message = error,
                }
            }
            None
        }
        "leave" => {
            guard.shortcut_recording = false;
            if let Ok(mut runtime) = hook_runtime.lock() {
                runtime.recording = false;
            }
            None
        }
        "toggleRecording" => {
            drop(guard);
            let phase = core.lock().unwrap().phase.clone();
            match phase.as_str() {
                "recording" => finish_recording(core),
                "pending" => insert_pending(core),
                _ => start_recording(core, handle),
            }
            None
        }
        "cancelRecording" => {
            drop(guard);
            cancel(core);
            None
        }
        "refreshPermissions" => None,
        "armInputTest" => {
            if !busy && guard.phase != "pending" && !guard.shortcut_recording {
                guard.input_test_armed = !guard.input_test_armed;
                guard.message = if guard.input_test_armed {
                    "请在 5 秒内点击一个空白文本框，将自动输入「语音输入测试」。这次不录音、不调用 API。".into()
                } else {
                    "输入测试已取消。".into()
                };
                if guard.input_test_armed {
                    let test_generation = guard.generation;
                    drop(guard);
                    let timer_handle = handle.clone();
                    std::thread::Builder::new()
                        .name("voice-input-test".into())
                        .spawn(move || {
                            std::thread::sleep(INPUT_TEST_DELAY);
                            timer_handle.send(Op::InputTestFire { generation: test_generation });
                        })
                        .ok();
                }
            }
            None
        }
        "requestMicrophone" => None,
        "openAccessibility" => None,
        "recordShortcut" | "cancelShortcut" => {
            if action == "recordShortcut" && !busy {
                guard.shortcut_recording = true;
                drop(guard);
                if let Ok(mut runtime) = hook_runtime.lock() {
                    runtime.recording = true;
                }
                let timer_handle = handle.clone();
                std::thread::Builder::new()
                    .name("voice-shortcut-watchdog".into())
                    .spawn(move || {
                        std::thread::sleep(SHORTCUT_RECORD_TIMEOUT);
                        timer_handle.send(Op::RecordTimeout);
                    })
                    .ok();
            } else if action == "cancelShortcut" {
                drop(guard);
                end_shortcut_recording(core, hook_runtime);
            }
            None
        }
        "setShortcut" => {
            drop(guard);
            let key_code = body.get("keyCode").and_then(Value::as_u64).unwrap_or_default() as u16;
            let modifiers = body.get("modifiers").and_then(Value::as_u64).unwrap_or_default();
            let mouse_button = body.get("mouseButton").and_then(Value::as_u64).map(|value| value as u32);
            apply_shortcut(core, hook_runtime, key_code, modifiers, mouse_button, conflicts);
            None
        }
        "saveDictionary" => {
            let Some(words) = body.get("dictionary").and_then(Value::as_array) else { return None };
            let list: Vec<String> = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            guard.dictionary_save_outcome = Some(false);
            if busy || guard.shortcut_recording {
                guard.message = "正在处理语音或录制快捷键，请完成后再修改设置。".into();
                return None;
            }
            let mut next = guard.settings.clone();
            next.dictionary = list;
            match guard.save_settings_file(&next) {
                Ok(()) => {
                    guard.settings = next.validated().unwrap_or(next);
                    guard.dictionary_save_outcome = Some(true);
                    guard.message = "词库已更新。".into();
                }
                Err(error) => guard.message = error,
            }
            None
        }
        "savePrompt" => {
            let Some(prompt) = body.get("prompt").and_then(Value::as_str) else {
                guard.message = "整理提示词不能为空，可恢复默认后保存。".into();
                return None;
            };
            guard.prompt_save_outcome = Some(false);
            if busy || guard.shortcut_recording {
                return None;
            }
            let default_prompt = guard.default_cleanup_prompt.clone();
            match VoiceSettings::validate_cleanup_prompt(prompt) {
                Ok(()) => {
                    let mut next = guard.settings.clone();
                    next.custom_cleanup_prompt = (prompt != default_prompt).then(|| prompt.to_string());
                    match guard.save_settings_file(&next) {
                        Ok(()) => {
                            guard.settings = next.validated().unwrap_or(next);
                            guard.prompt_save_outcome = Some(true);
                            guard.message = "提示词已保存，下次录音生效。".into();
                        }
                        Err(error) => guard.message = error,
                    }
                }
                Err(error) => guard.message = error,
            }
            None
        }
        "setMicrophone" => {
            guard.microphone_save_outcome = Some(false);
            if busy || guard.shortcut_recording {
                return None;
            }
            let uid = body.get("uid").and_then(Value::as_str).unwrap_or_default().to_string();
            // Empty selects the system default; an explicit device must be
            // connected right now (Mac microphones.contains parity).
            let known = uid.is_empty() || capture::microphones().iter().any(|(id, _)| *id == uid);
            if !known {
                return None;
            }
            let mut next = guard.settings.clone();
            next.microphone_uid = uid;
            match guard.save_settings_file(&next) {
                Ok(()) => {
                    guard.settings = next.validated().unwrap_or(next);
                    guard.microphone_save_outcome = Some(true);
                }
                Err(_) => {}
            }
            None
        }
        "openAlibabaKeyHelp" => {
            win::shell_open("https://help.aliyun.com/zh/model-studio/get-api-key");
            None
        }
        "requestKeyStatus" => {
            let request_id = body.get("requestID").and_then(Value::as_i64).unwrap_or(-1);
            if request_id >= 0 {
                if let (Some(cleanup), Some(asr), Some(shared)) = (
                    body.get("cleanupEndpoint").and_then(Value::as_str),
                    body.get("asrEndpoint").and_then(Value::as_str),
                    body.get("sharedKey").and_then(Value::as_bool),
                ) {
                    let mut draft = guard.settings.clone();
                    draft.cleanup_endpoint = cleanup.to_string();
                    draft.asr_endpoint = asr.to_string();
                    draft.shared_key = shared;
                    if let Ok(origins) = settings::credential_origins(&draft) {
                        let keys = settings::key_status(&draft);
                        guard.key_status_reply = Some(json!({
                            "requestID": request_id,
                            "origins": origins,
                            "sharedKey": shared,
                            "keys": keys,
                        }));
                    }
                }
            }
            None
        }
        "saveSettings" => {
            guard.save_outcome = Some(false);
            let Some(incoming) = body.get("settings") else { return None };
            if busy || guard.shortcut_recording {
                guard.message = "正在处理语音或录制快捷键，请完成后再修改设置。".into();
                return None;
            }
            let mut fields: Value = serde_json::to_value(&guard.settings).unwrap_or_else(|_| json!({}));
            if let (Some(fields_object), Some(incoming_object)) = (fields.as_object_mut(), incoming.as_object()) {
                for key in ["asrProvider", "asrEndpoint", "asrModel", "asrMode", "realtimeModel", "speculativeCleanup", "cleanupServiceTier", "cleanupEndpoint", "cleanupModel", "cleanupProtocol", "sharedKey"] {
                    if let Some(value) = incoming_object.get(key) {
                        fields_object.insert(key.to_string(), value.clone());
                    }
                }
            }
            let parsed: VoiceSettings = match serde_json::from_value(fields) {
                Ok(value) => value,
                Err(error) => {
                    guard.message = format!("保存失败，请检查设置和 Key 后重试：{error}");
                    return None;
                }
            };
            let validated = match parsed.validated() {
                Ok(value) => value,
                Err(error) => {
                    guard.message = format!("保存失败，请检查设置和 Key 后重试：{error}");
                    return None;
                }
            };
            // Keys bind to the endpoint origin they were entered for.
            let new_keys = json!({
                "cleanup": body.get("cleanupKey").and_then(Value::as_str).unwrap_or(""),
                "asr": if validated.shared_key { "" } else { body.get("asrKey").and_then(Value::as_str).unwrap_or("") },
            });
            let origins = body.get("keyOrigins").cloned().unwrap_or(json!({}));
            if let Err(error) = settings::validate_key_destinations(&origins, &validated, &new_keys) {
                guard.message = format!("保存失败，请检查设置和 Key 后重试：{error}");
                return None;
            }
            if let Some(cleanup) = new_keys.get("cleanup").and_then(Value::as_str).filter(|k| !k.is_empty()) {
                if let Err(error) = settings::save_key(cleanup, "cleanup", &validated) {
                    guard.message = format!("保存失败，请检查设置和 Key 后重试：{error}");
                    return None;
                }
            }
            if !validated.shared_key {
                if let Some(asr) = new_keys.get("asr").and_then(Value::as_str).filter(|k| !k.is_empty()) {
                    if let Err(error) = settings::save_key(asr, "asr", &validated) {
                        guard.message = format!("保存失败，请检查设置和 Key 后重试：{error}");
                        return None;
                    }
                }
            }
            match guard.save_settings_file(&validated) {
                Ok(()) => {
                    guard.settings = validated;
                    guard.save_outcome = Some(true);
                    if guard.phase == "error" {
                        guard.phase = "idle".into();
                    }
                    guard.message = "设置已保存，可以到语音输入页试录。".into();
                }
                Err(error) => guard.message = format!("保存失败，请检查设置和 Key 后重试：{error}"),
            }
            None
        }
        "copyResult" => {
            let kind = body.get("kind").and_then(Value::as_str).unwrap_or("cleaned");
            let text = if kind == "raw" { guard.raw_text.clone() } else { guard.cleaned_text.clone() };
            if !text.is_empty() {
                match crate::pocket::clipboard::write_clipboard(&crate::pocket::clipboard::WritePayload::Text { text }, true) {
                    Ok(()) => guard.message = "已复制。".into(),
                    Err(error) => log.append(format!("voice copy failed: {error}\n").as_bytes()),
                }
            }
            None
        }
        "clearResult" => {
            if !busy {
                reset_session(&mut guard, "本次输入已取消。");
            }
            None
        }
        _ => None,
    }
}

/// VoiceHotkey.label parity for the Windows encoding: "Ctrl + Shift + K" and
/// the two mouse side buttons (Mac-side names; the runtime strings surface in
/// the zh-first UI).
pub fn shortcut_label(settings: &VoiceSettings) -> String {
    if let Some(button) = settings.shortcut_mouse_button {
        let name = match button {
            0x05 => "鼠标侧键 1", // XBUTTON1
            0x06 => "鼠标侧键 2", // XBUTTON2
            _ => "鼠标按键",
        };
        return with_modifiers(settings.active_shortcut_modifiers(), name);
    }
    with_modifiers(settings.active_shortcut_modifiers(), &key_name(settings.shortcut_key_code))
}

fn with_modifiers(modifiers: u64, base: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if modifiers & hotkeys::MOD_CONTROL != 0 {
        parts.push("Ctrl");
    }
    if modifiers & hotkeys::MOD_ALT != 0 {
        parts.push("Alt");
    }
    if modifiers & hotkeys::MOD_SHIFT != 0 {
        parts.push("Shift");
    }
    parts.push(base);
    parts.join(" + ")
}

fn key_name(vk: u16) -> String {
    match vk {
        0x08 => "Backspace",
        0x09 => "Tab",
        0x0D => "Enter",
        0x14 => "Caps Lock",
        0x1B => "Esc",
        0x20 => "Space",
        0x21 => "Page Up",
        0x22 => "Page Down",
        0x23 => "End",
        0x24 => "Home",
        0x25..=0x28 => "方向键",
        0x2D => "Insert",
        0x2E => "Delete",
        0x30..=0x39 | 0x41..=0x5A => return ((vk as u8) as char).to_string(),
        0x5B | 0x5C => "Win",
        0x70..=0x87 => return format!("F{}", vk - 0x70 + 1),
        0xA0..=0xA5 => "修饰键",
        _ => return format!("Key 0x{vk:02X}"),
    }
    .to_string()
}

/// Generic Windows-native chord-conflict sources shared by every shortcut
/// holder: plain keys taken by the AI assistant slots and the smart selection
/// chord. Pocket prefix holds use a Windows-specific model and are not
/// compared. Callers pass their own copy of the two messages.
pub fn chord_conflict(
    key_code: u16,
    modifiers: u64,
    mouse_button: Option<u16>,
    conflicts: &Arc<ConflictContext>,
    ai_message: &str,
    selection_message: &str,
) -> Option<String> {
    if mouse_button.is_none() && modifiers == 0 {
        let codex = conflicts.hotkeys.lock().unwrap();
        if codex.bindings.iter().any(|binding| binding.vk == key_code) {
            return Some(ai_message.to_string());
        }
    }
    if mouse_button.is_some() {
        // The selection shortcut is a keyboard chord on Windows: no overlap.
        return None;
    }
    let selection = conflicts.selection.lock().unwrap();
    let shortcut = &selection.config.shortcut;
    if shortcut.modifier_only {
        return None;
    }
    let trigger_vk = keymap::vk_from_mac(shortcut.key_code)?;
    if trigger_vk != key_code {
        return None;
    }
    // The chord's required modifiers (selection Carbon flags → MOD bits).
    let mut required = 0u64;
    if shortcut.modifiers & crate::selection::keys::CARBON_SHIFT != 0 {
        required |= hotkeys::MOD_SHIFT;
    }
    if shortcut.modifiers & crate::selection::keys::CARBON_CONTROL != 0 {
        required |= hotkeys::MOD_CONTROL;
    }
    if shortcut.modifiers & crate::selection::keys::CARBON_OPTION != 0 {
        required |= hotkeys::MOD_ALT;
    }
    if shortcut.modifiers & crate::selection::keys::CARBON_CMD != 0 {
        required |= hotkeys::MOD_WIN;
    }
    (required == modifiers).then(|| selection_message.to_string())
}

/// VoiceConflictPolicy.issue parity over the Windows-native conflict sources:
/// plain keys taken by the AI assistant slots and the smart selection chord.
/// Pocket prefix holds use a Windows-specific model and are not compared.
fn conflict_issue(settings: &VoiceSettings, conflicts: &Arc<ConflictContext>) -> Option<String> {
    let ai_message = "此快捷键已用于 AI 助手，请更换语音输入快捷键。";
    let selection_message = "此快捷键已用于智能框选，请更换其中一个快捷键。";
    let mouse_button = settings.shortcut_mouse_button.map(|button| button as u16);
    chord_conflict(
        settings.shortcut_key_code,
        settings.shortcut_modifiers,
        mouse_button,
        conflicts,
        ai_message,
        selection_message,
    )
}

/// VoiceInputController.applyShortcut parity: validate, check conflicts,
/// persist, then re-arm the hook. On failure the previous settings stay
/// active and the message explains why.
fn apply_shortcut(
    core: &SharedCore,
    hook_runtime: &Arc<Mutex<VoiceHookRuntime>>,
    key_code: u16,
    modifiers: u64,
    mouse_button: Option<u32>,
    conflicts: &Arc<ConflictContext>,
) {
    if let Err(error) = settings::valid_shortcut(key_code, modifiers, mouse_button) {
        fail_shortcut(core, hook_runtime, error);
        return;
    }
    let next = {
        let guard = core.lock().unwrap();
        let mut next = guard.settings.clone();
        if mouse_button.is_none() {
            next.shortcut_key_code = key_code;
            next.shortcut_modifiers = modifiers;
            next.shortcut_mouse_modifiers = None;
        } else {
            next.shortcut_mouse_modifiers = Some(modifiers);
        }
        next.shortcut_mouse_button = mouse_button;
        next
    };
    if let Some(issue) = conflict_issue(&next, conflicts) {
        fail_shortcut(core, hook_runtime, issue);
        return;
    }
    let mut guard = core.lock().unwrap();
    match next.validated() {
        Ok(validated) => match guard.save_settings_file(&validated) {
            Ok(()) => {
                guard.settings = validated;
                guard.shortcut_save_outcome = Some(true);
                guard.shortcut_recording = false;
                guard.message = format!("快捷键已设为 {}。", shortcut_label(&guard.settings));
            }
            Err(error) => return fail_shortcut(core, hook_runtime, error),
        },
        Err(error) => return fail_shortcut(core, hook_runtime, error),
    }
    drop(guard);
    if let Ok(mut runtime) = hook_runtime.lock() {
        runtime.recording = false;
    }
}

fn fail_shortcut(core: &SharedCore, hook_runtime: &Arc<Mutex<VoiceHookRuntime>>, reason: String) {
    if let Ok(mut guard) = core.lock() {
        guard.shortcut_recording = false;
        guard.shortcut_save_outcome = Some(false);
        guard.message = format!("快捷键未更改：{reason}");
    }
    if let Ok(mut runtime) = hook_runtime.lock() {
        runtime.recording = false;
    }
}

fn reset_session(guard: &mut VoiceCore, message: &str) {
    guard.generation += 1;
    guard.phase = "idle".into();
    guard.message = message.to_string();
    guard.raw_text.clear();
    guard.cleaned_text.clear();
    guard.delivery.clear();
    guard.timings = json!({});
    guard.input_test_armed = false;
    guard.asr_route = "file".into();
}

fn cancel(core: &SharedCore) {
    let mut guard = core.lock().unwrap();
    if let Some(handle) = guard.capture.take() {
        handle.stop.store(true, Ordering::Relaxed);
    }
    reset_session(&mut guard, "本次输入已取消。");
}

fn fail(core: &SharedCore, text: &str) {
    let mut guard = core.lock().unwrap();
    if let Some(handle) = guard.capture.take() {
        handle.stop.store(true, Ordering::Relaxed);
    }
    guard.generation += 1;
    guard.phase = "error".into();
    guard.message = text.to_string();
    guard.raw_text.clear();
    guard.cleaned_text.clear();
    guard.delivery.clear();
}

fn start_recording(core: &SharedCore, handle: &VoiceHandle) {
    {
        let mut guard = core.lock().unwrap();
        if !guard.enabled || matches!(guard.phase.as_str(), "starting" | "recording" | "transcribing" | "cleaning" | "inserting" | "pending") {
            return;
        }
        guard.generation += 1;
        guard.phase = "recording".into();
        guard.message = "正在录音…".into();
        guard.raw_text.clear();
        guard.cleaned_text.clear();
        guard.delivery.clear();
        guard.timings = json!({});
        let capture = CaptureHandle::default();
        guard.capture = Some(capture.clone());
        let uid = guard.settings.microphone_uid.clone();
        let generation = guard.generation;
        drop(guard);
        let worker = handle.clone();
        let log = Arc::new(WorkerLog::new(std::env::temp_dir().join("voice-capture.log")));
        std::thread::Builder::new()
            .name("voice-capture".into())
            .spawn(move || {
                let samples = capture::record(capture, &uid, &log);
                let _ = worker.send(Op::CaptureDone { generation, samples: samples.ok() });
            })
            .ok();
    }
}

fn finish_recording(core: &SharedCore) {
    let mut guard = core.lock().unwrap();
    if guard.phase != "recording" {
        return;
    }
    guard.phase = "transcribing".into();
    guard.message = "正在识别语音…".into();
    if let Some(handle) = guard.capture.take() {
        handle.stop.store(true, Ordering::Relaxed);
    }
}

/// The pending-phase action: paste the retained refined text once the user has
/// selected a destination input field.
fn insert_pending(core: &SharedCore) {
    let text = {
        let mut guard = core.lock().unwrap();
        if guard.phase != "pending" || guard.cleaned_text.is_empty() {
            return;
        }
        guard.phase = "inserting".into();
        guard.message = "正在填入已整理的文字…".into();
        guard.cleaned_text.clone()
    };
    let result = insertion::insert(&text);
    if let Ok(mut guard) = core.lock() {
        guard.delivery = result.message().to_string();
        match result {
            insertion::InsertResult::Dispatched => {
                guard.phase = "done".into();
                guard.message = "输入完成。".into();
            }
            insertion::InsertResult::Copied => {
                guard.phase = "pending".into();
                guard.message = "文字已保留。点击输入框后按快捷键即可粘贴；Esc 取消。".into();
            }
        }
    }
}

/// The transcription → refinement → insertion pipeline. The samples arrive on
/// the worker thread; every API call reports its progress through the phase.
fn complete_session(core: &SharedCore, generation: u64, samples: Option<Vec<f32>>, log: &Arc<WorkerLog>) {
    let samples = {
        let mut guard = core.lock().unwrap();
        if guard.generation != generation || guard.phase != "transcribing" {
            return;
        }
        guard.capture = None;
        match samples {
            Some(samples) if !samples.is_empty() => samples,
            _ => {
                drop(guard);
                fail(core, "没有录到声音，请检查麦克风后重试。");
                return;
            }
        }
    };
    let (settings, keys) = {
        let guard = core.lock().unwrap();
        (guard.settings.clone(), read_session_keys(&guard))
    };
    let keys = match keys {
        Ok(keys) => keys,
        Err(error) => {
            fail(core, &error);
            return;
        }
    };
    let started = Instant::now();
    let raw = match api::transcribe_samples(&samples, &settings, &keys.1) {
        Ok(raw) => raw,
        Err(error) => {
            log.append(format!("[voice] asr failed: {error}\n").as_bytes());
            fail(core, &error);
            return;
        }
    };
    {
        let mut guard = core.lock().unwrap();
        if guard.generation != generation {
            return;
        }
        guard.raw_text = raw.clone();
        guard.phase = "cleaning".into();
        guard.message = "正在整理语句…".into();
    }
    if raw.trim().is_empty() {
        fail(core, "没有识别到有效文字，请再试一次。");
        return;
    }
    let default_prompt = core.lock().unwrap().default_cleanup_prompt.clone();
    let prompt = settings.resolved_cleanup_prompt(&default_prompt).unwrap_or(default_prompt);
    let cleaned = match api::cleanup(&raw, &settings, &keys.0, &prompt) {
        Ok(cleaned) => cleaned,
        Err(error) => {
            log.append(format!("[voice] cleanup failed: {error}\n").as_bytes());
            fail(core, &error);
            return;
        }
    };
    {
        let mut guard = core.lock().unwrap();
        if guard.generation != generation {
            return;
        }
        if cleaned.trim().is_empty() {
            drop(guard);
            fail(core, "整理后没有正文，原始转写已保留，可复制原文。");
            return;
        }
        guard.cleaned_text = cleaned.clone();
        guard.phase = "inserting".into();
        guard.message = "正在自动输入…".into();
    }
    let result = insertion::insert(&cleaned);
    let mut guard = core.lock().unwrap();
    if guard.generation != generation {
        return;
    }
    guard.delivery = result.message().to_string();
    let elapsed = (Instant::now() - started).as_secs_f64();
    guard.timings = json!({"total": elapsed});
    match result {
        insertion::InsertResult::Dispatched => {
            guard.phase = "done".into();
            guard.message = "输入完成。".into();
        }
        insertion::InsertResult::Copied => {
            guard.phase = "done".into();
            guard.message = "已复制到剪贴板。".into();
        }
    }
}

fn read_session_keys(guard: &VoiceCore) -> Result<(String, String), String> {
    let cleanup = settings::read_key("cleanup", &guard.settings)?;
    let cleanup = cleanup.filter(|key| !key.is_empty()).ok_or_else(|| "请先在设置中保存 API Key。".to_string())?;
    let asr = if guard.settings.shared_key {
        cleanup.clone()
    } else {
        settings::read_key("asr", &guard.settings)?.filter(|key| !key.is_empty()).ok_or_else(|| "请先保存语音识别 API Key。".to_string())?
    };
    Ok((cleanup, asr))
}

/// Builds the state snapshot. The hook runtime flag is read before the core
/// lock; the hook thread only ever try_locks its own runtime, so no lock
/// ordering hazard exists.
fn snapshot(core: &SharedCore) -> Value {
    let guard = core.lock().unwrap();
    let busy = matches!(guard.phase.as_str(), "starting" | "recording" | "transcribing" | "cleaning" | "inserting" | "pending");
    let keys = settings::key_status(&guard.settings);
    let devices = if busy { Vec::new() } else { capture::microphones() };
    let default_name = capture::default_microphone_name();
    let selected_available = guard.settings.microphone_uid.is_empty()
        || devices.iter().any(|(id, _)| *id == guard.settings.microphone_uid);
    let (level, elapsed) = match guard.capture.as_ref() {
        Some(handle) if guard.phase == "recording" => (handle.level() as f64, handle.elapsed_secs()),
        _ => (0.0, 0.0),
    };
    json!({
        "microphones": {"devices": devices.iter().map(|(uid, name)| json!({"uid": uid, "name": name})).collect::<Vec<_>>(), "defaultName": default_name, "selectedAvailable": selected_available},
        "servicePresets": guard.service_presets,
        "phase": guard.phase,
        "message": guard.message,
        "enabled": guard.enabled,
        "blockedReason": if guard.load_issue.is_empty() { Value::Null } else { Value::String(guard.load_issue.clone()) },
        "keyStatusReply": guard.key_status_reply.clone().unwrap_or(json!({})),
        "elapsed": elapsed,
        "level": level,
        "shortcutLabel": shortcut_label(&guard.settings),
        "shortcutRecording": guard.shortcut_recording,
        "hotkeyReady": true,
        "permissions": {"microphone": if devices.is_empty() && !busy { "denied" } else { "authorized" }, "accessibility": true},
        "settings": serde_json::to_value(&guard.settings).unwrap_or(json!({})),
        "hasASRKey": keys["hasASRKey"],
        "hasCleanupKey": keys["hasCleanupKey"],
        "rawText": guard.raw_text,
        "cleanedText": guard.cleaned_text,
        "timings": guard.timings,
        "delivery": guard.delivery,
        "featureAdded": guard.feature_added,
        "inputTestArmed": guard.input_test_armed,
        "insertionStatus": guard.insertion_status,
        "settingsSaved": guard.save_outcome,
        "dictionarySaved": guard.dictionary_save_outcome,
        "microphoneSaved": guard.microphone_save_outcome,
        "shortcutSaved": guard.shortcut_save_outcome,
        "promptSaved": guard.prompt_save_outcome,
        "defaultCleanupPrompt": guard.default_cleanup_prompt,
        "diagnostics": {"service": CREDENTIAL_SERVICE, "asrRoute": guard.asr_route},
    })
}

// The capture thread feeds the transcriber through the worker channel; level
// and elapsed ride the shared CaptureHandle atomics and reach the page through
// the pushed state events.
use std::sync::atomic::Ordering;
