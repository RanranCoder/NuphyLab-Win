// Voice Input (Windows port of native/voice-input): settings store, Windows
// Credential Manager keys, WASAPI recording, transcription/refinement API
// calls, clipboard insertion and the bridge ops answered from a dedicated
// worker thread. The JSON shapes follow the macOS implementation so runtime
// diagnostics and the settings file stay portable.
pub mod api;
pub mod capture;
pub mod insertion;
pub mod settings;

use capture::CaptureHandle;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::worker::WorkerLog;
use crate::UserEvent;
use settings::{VoiceSettings, CREDENTIAL_SERVICE};

/// Messages the voice-input worker understands.
pub enum Op {
    Ipc { id: i64, values: Value },
    ServerReady { base: String, token: String },
    HotkeyToggle,
    HotkeyCancel,
    /// Shortcut capture finished (pocket recorder parity).
    Recorded { outcome: Value },
    RecordTimeout,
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
}

pub struct VoiceCore {
    pub data_dir: PathBuf,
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
    pub elapsed: f64,
    pub level: f64,
    pub timings: Value,
    pub generation: u64,
    pub ui_ready: bool,
    pub hotkey_ready: bool,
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
    pub server: Option<(String, String)>,
    pub capture: Option<CaptureHandle>,
    pub session_keys: Option<(String, String)>,
    pub preview: bool,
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
            data_dir: data_dir.to_path_buf(),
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
            elapsed: 0.0,
            level: 0.0,
            timings: json!({}),
            generation: 0,
            ui_ready: false,
            hotkey_ready: false,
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
            server: None,
            capture: None,
            session_keys: None,
            preview: false,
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

/// Spawns the voice-input worker. The hotkey hook lives in the shell's
/// shared low-level keyboard/mouse hook and forwards Op::HotkeyToggle.
pub fn spawn(data_dir: &Path, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) -> VoiceHandle {
    let core: SharedCore = Arc::new(Mutex::new(VoiceCore::open(data_dir)));
    let (sender, receiver) = channel::<Op>();
    let handle = VoiceHandle { sender };
    let worker_core = core.clone();
    let worker_handle = handle.clone();
    std::thread::Builder::new()
        .name("voice-worker".into())
        .spawn(move || worker_loop(worker_core, worker_handle, receiver, log, proxy))
        .expect("voice worker thread");
    handle
}

fn worker_loop(core: SharedCore, handle: VoiceHandle, receiver: Receiver<Op>, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) {
    while let Ok(op) = receiver.recv() {
        match op {
            Op::Ipc { id, values } => {
                let action = values.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
                let reply = handle_action(&core, &action, &values, &log, &handle);
                let state = state_snapshot(&core);
                let payload = state.to_string();
                let _ = proxy.send_event(UserEvent::BridgeReply { id, ok: reply.is_none(), payload: Some(payload), error: reply.clone() });
                log.append(format!("voice action={action} ok={}\n", reply.is_none()).as_bytes());
            }
            Op::ServerReady { base, token } => {
                core.lock().unwrap().server = Some((base, token));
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
            }
            Op::HotkeyCancel => {
                let mut guard = core.lock().unwrap();
                if guard.shortcut_recording {
                    guard.shortcut_recording = false;
                }
            }
            Op::Recorded { .. } | Op::RecordTimeout => {}
            Op::CaptureDone { generation, samples } => {
                complete_session(&core, generation, samples, &log);
            }
        }
    }
}

/// Mirrors the Mac controller's message contract: mutations own their result,
/// and every reply carries the full state snapshot.
fn handle_action(core: &SharedCore, action: &str, body: &Value, log: &Arc<WorkerLog>, handle: &VoiceHandle) -> Option<String> {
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
            }
            None
        }
        "requestMicrophone" => None,
        "openAccessibility" => None,
        "recordShortcut" | "cancelShortcut" => {
            if action == "recordShortcut" && !busy {
                guard.shortcut_recording = true;
            } else if action == "cancelShortcut" {
                guard.shortcut_recording = false;
            }
            None
        }
        "setShortcut" => {
            guard.shortcut_save_outcome = Some(false);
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
            None
        }
        "openAlibabaKeyHelp" => None,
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

fn reset_session(guard: &mut VoiceCore, message: &str) {
    guard.generation += 1;
    guard.phase = "idle".into();
    guard.message = message.to_string();
    guard.raw_text.clear();
    guard.cleaned_text.clear();
    guard.delivery.clear();
    guard.timings = json!({});
    guard.level = 0.0;
    guard.elapsed = 0.0;
    guard.input_test_armed = false;
    guard.asr_route = "file".into();
}

fn cancel(core: &SharedCore) {
    let mut guard = core.lock().unwrap();
    if let Some(handle) = guard.capture.take() {
        handle.stop.store(true, Ordering::Relaxed);
    }
    guard.session_keys = None;
    guard.preview = false;
    reset_session(&mut guard, "本次输入已取消。");
}

fn fail(core: &SharedCore, text: &str) {
    let mut guard = core.lock().unwrap();
    if let Some(handle) = guard.capture.take() {
        handle.stop.store(true, Ordering::Relaxed);
    }
    guard.session_keys = None;
    guard.preview = false;
    guard.generation += 1;
    guard.phase = "error".into();
    guard.message = text.to_string();
    guard.level = 0.0;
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
        guard.elapsed = 0.0;
        guard.level = 0.0;
        guard.preview = true;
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
    {
        let mut guard = core.lock().unwrap();
        if guard.phase != "pending" || guard.cleaned_text.is_empty() {
            return;
        }
        guard.phase = "inserting".into();
        guard.message = "正在填入已整理的文字…".into();
        let text = guard.cleaned_text.clone();
        drop(guard);
        let result = insertion::insert(&text);
        let mut guard = core.lock().unwrap();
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
    let audio = {
        let mut guard = core.lock().unwrap();
        if guard.generation != generation || guard.phase != "transcribing" {
            return;
        }
        guard.capture = None;
        match samples {
            Some(samples) if !samples.is_empty() => capture::wav_bytes(&samples),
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
    let raw = match api::transcribe(&audio, &settings, &keys.1) {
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

fn state_snapshot(core: &SharedCore) -> Value {
    let guard = core.lock().unwrap();
    let busy = matches!(guard.phase.as_str(), "starting" | "recording" | "transcribing" | "cleaning" | "inserting" | "pending");
    let keys = settings::key_status(&guard.settings);
    json!({
        "microphones": {"devices": [], "defaultName": "", "selectedAvailable": true},
        "servicePresets": guard.service_presets,
        "phase": guard.phase,
        "message": guard.message,
        "enabled": guard.enabled,
        "blockedReason": if guard.load_issue.is_empty() { Value::Null } else { Value::String(guard.load_issue.clone()) },
        "keyStatusReply": guard.key_status_reply.clone().unwrap_or(json!({})),
        "elapsed": guard.elapsed,
        "level": guard.level,
        "shortcutLabel": "",
        "shortcutRecording": guard.shortcut_recording,
        "hotkeyReady": guard.hotkey_ready,
        "permissions": {"microphone": busy, "accessibility": true},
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
// and elapsed ride the shared CaptureHandle atomics.
use std::sync::atomic::Ordering;
