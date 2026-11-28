// Voice Control (Windows port of LabVoiceControl, Windows-degraded): the
// command shortcut fires a two-press flow — press once, the page starts
// listening, press again to run. Transcription degrades to the voice-input
// cloud ASR channel (no on-device SFSpeechRecognizer on Windows): the shell
// records through the WASAPI pipeline and transcribes on finish. Command
// understanding goes through the model via /api/selection (interpret op) so
// the API key never leaves the server. Action execution happens in the page
// (voice-control-actions.ts).
//
// Windows degradations versus the Mac feature (surfaced honestly):
//   • no live partial transcript — the page sees phases only; the words land
//     with the final reply;
//   • silence detection drives the auto-finish instead of recognizer phrase
//     boundaries (1.6 s quiet after speech starts, 12 s cap; manual mode 60 s
//     deadline);
//   • standalone left/right modifier shortcuts ("Left Control") are rejected
//     — Windows has no modifier-tap hotkeys; named chords work.
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::voiceinput::hotkeys::VoiceHookRuntime;
use crate::worker::WorkerLog;
use crate::UserEvent;

pub mod hotkeys;

use hotkeys::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};

const RECORD_TIMEOUT: Duration = Duration::from_secs(15);
const SILENCE_FINISH: Duration = Duration::from_millis(1600);
const AUTO_FINISH_CAP: Duration = Duration::from_secs(12);
const MANUAL_DEADLINE: Duration = Duration::from_secs(60);
const PENDING_PRESS_TTL: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const SILENCE_LEVEL: f32 = 0.01;
const XBUTTON1: u16 = 0x05;
const XBUTTON2: u16 = 0x06;
const NO_ASR_NOTE: &str = "语音控制复用语音输入的识别服务：请先在语音输入中选择服务并保存 API Key。";

pub enum Op {
    Ipc { id: i64, values: Value },
    /// The node server announced its URL/token (UserEvent::Ready).
    ServerReady { base: String, token: String },
    HotkeyPressed,
    CancelRecording,
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
    RecordTimeout { session: String },
    /// Transcription thread finished (ok=false carries the error message).
    TranscribeDone { session: String, ok: bool, text: String },
}

#[derive(Clone)]
pub struct VoiceControlHandle {
    sender: Sender<Op>,
}

impl VoiceControlHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
    }

    pub fn sender(&self) -> Sender<Op> {
        self.sender.clone()
    }
}

struct Shortcut {
    key_code: u16,
    modifiers: u64,
    mouse_button: Option<u16>,
}

impl Shortcut {
    fn from_json(value: &Value) -> Option<Shortcut> {
        let key_code = value.get("keyCode").and_then(Value::as_u64)? as u16;
        let modifiers = value.get("modifiers").and_then(Value::as_u64).unwrap_or(0);
        let mouse_button = value.get("mouseButton").and_then(Value::as_u64).map(|b| b as u16);
        Some(Shortcut { key_code, modifiers, mouse_button })
    }

    fn to_json(&self) -> Value {
        let mut value = json!({ "keyCode": self.key_code, "modifiers": self.modifiers });
        if let Some(button) = self.mouse_button {
            value["mouseButton"] = json!(button);
        }
        value
    }

    fn label(&self) -> String {
        if let Some(button) = self.mouse_button {
            return match button {
                XBUTTON1 => "鼠标侧键 1".into(),
                XBUTTON2 => "鼠标侧键 2".into(),
                other => format!("鼠标按键 {other}"),
            };
        }
        chord_label(self.key_code, self.modifiers)
    }
}

fn chord_label(key_code: u16, modifiers: u64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if modifiers & MOD_CONTROL != 0 {
        parts.push("Ctrl".to_string());
    }
    if modifiers & MOD_ALT != 0 {
        parts.push("Alt".to_string());
    }
    if modifiers & MOD_SHIFT != 0 {
        parts.push("Shift".to_string());
    }
    match crate::colorpicker::key_name(key_code) {
        Some(name) => parts.push(name),
        None => parts.push(format!("VK {:#04X}", key_code)),
    }
    parts.join("+")
}

/// Named-shortcut parsing for setInputShortcut ("Q", "Control+Shift+Q"):
/// modifiers accept Control/Ctrl/Shift/Alt/Option/Win/Command; the last
/// token must be a real key. Standalone modifiers (the recognizer may say
/// "Left Control") fail — Windows has no modifier-tap hotkeys.
pub fn parse_named_shortcut(name: &str) -> Result<(u16, u64), ()> {
    let cleaned = name.trim().trim_start_matches("字母 ").trim();
    if cleaned.is_empty() {
        return Err(());
    }
    let mut modifiers = 0u64;
    let mut key: Option<u16> = None;
    for token in cleaned.split(['+', ' ']).filter(|token| !token.is_empty()) {
        match token.to_lowercase().as_str() {
            "control" | "ctrl" => {
                modifiers |= MOD_CONTROL;
                key = None;
            }
            "shift" => {
                modifiers |= MOD_SHIFT;
                key = None;
            }
            "alt" | "option" => {
                modifiers |= MOD_ALT;
                key = None;
            }
            "win" | "command" | "cmd" => {
                // The Win key is an extra modifier that valid_shortcut rejects.
                modifiers |= 0x8;
                key = None;
            }
            token => {
                if key.is_some() || modifiers & 0x8 != 0 {
                    return Err(());
                }
                key = Some(named_key_vk(token).ok_or(())?);
            }
        }
    }
    let vk = key.ok_or(())?;
    Ok((vk, modifiers))
}

/// The named key table (lowercase token → VK), matching the labels the
/// interpreter is told to produce ("Q", "Home", "F5", …).
fn named_key_vk(token: &str) -> Option<u16> {
    let token = token.trim().to_lowercase();
    let single = match token.as_str() {
        "space" | "空格" => 0x20,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "page up" => 0x21,
        "pagedown" | "page down" => 0x22,
        "insert" => 0x2D,
        "delete" | "del" => 0x2E,
        ";" => 0xBA,
        "=" => 0xBB,
        "," => 0xBC,
        "-" => 0xBD,
        "." => 0xBE,
        "/" => 0xBF,
        "`" => 0xC0,
        "[" => 0xDB,
        "\\" => 0xDC,
        "]" => 0xDD,
        "'" => 0xDE,
        other if other.chars().count() == 1 => {
            let c = other.chars().next()?.to_ascii_uppercase();
            match c {
                '0'..='9' => c as u16,
                'A'..='Z' => c as u16,
                _ => return None,
            }
        }
        other => {
            if let Some(rest) = other.strip_prefix('f') {
                if let Ok(number) = rest.parse::<u16>() {
                    if (1..=24).contains(&number) {
                        return Some(0x6F + number);
                    }
                }
            }
            return None;
        }
    };
    Some(single)
}

struct CaptureSession {
    handle: crate::voiceinput::capture::CaptureHandle,
    manual: bool,
    reply_id: i64,
    session: String,
    started: Instant,
    silence_since: Option<Instant>,
    stopping: bool,
}

struct ControlState {
    data_dir: PathBuf,
    server: Option<(String, String)>,
    enabled: bool,
    shortcut: Option<Shortcut>,
    english: bool,
    recording: Option<(String, i64)>,
    last_record_reply: Option<i64>,
    pending_press: Option<(String, Instant)>,
    capture: Option<CaptureSession>,
}

impl ControlState {
    fn open(data_dir: &Path) -> ControlState {
        let mut state = ControlState {
            data_dir: data_dir.to_path_buf(),
            server: None,
            enabled: false,
            shortcut: None,
            english: false,
            recording: None,
            last_record_reply: None,
            pending_press: None,
            capture: None,
        };
        if let Ok(text) = std::fs::read_to_string(data_dir.join("voice-control.json")) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                state.enabled = value.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                state.shortcut = value.get("shortcut").and_then(Shortcut::from_json);
            }
        }
        state
    }

    fn save(&self) -> Result<(), String> {
        let body = json!({
            "enabled": self.enabled,
            "shortcut": self.shortcut.as_ref().map(Shortcut::to_json),
        });
        let bytes = serde_json::to_vec_pretty(&body).map_err(|e| e.to_string())?;
        let target = self.data_dir.join("voice-control.json");
        let temporary = self.data_dir.join(".voice-control.tmp");
        std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&temporary, &target).map_err(|e| e.to_string())
    }

    fn snapshot(&self) -> Value {
        let mut value = json!({
            "enabled": self.enabled,
            "phase": self.phase(),
            "transcript": "",
        });
        value["shortcutLabel"] = json!(self.shortcut.as_ref().map(Shortcut::label).unwrap_or_default());
        value
    }

    fn phase(&self) -> &'static str {
        match &self.capture {
            None => "idle",
            Some(capture) => {
                if capture.stopping {
                    "finishing"
                } else if capture.handle.elapsed_secs() > 0.0 {
                    "recording"
                } else {
                    "authorizing"
                }
            }
        }
    }

    fn sync_hook(&self, hook: &Arc<Mutex<hotkeys::VoiceControlHookRuntime>>) {
        let mut runtime = hook.lock().unwrap();
        let ready = self.enabled && self.recording.is_none() && self.capture.is_none();
        runtime.enabled = ready;
        runtime.recording = self.recording.is_some();
        match &self.shortcut {
            Some(shortcut) if ready || self.recording.is_some() => {
                if shortcut.mouse_button.is_some() {
                    runtime.mouse_button = shortcut.mouse_button;
                    runtime.mouse_modifiers = shortcut.modifiers;
                    runtime.key_vk = None;
                } else {
                    runtime.key_vk = Some(shortcut.key_code);
                    runtime.key_modifiers = shortcut.modifiers;
                    runtime.mouse_button = None;
                }
            }
            _ => {
                runtime.key_vk = None;
                runtime.mouse_button = None;
            }
        }
        if !self.enabled {
            runtime.key_vk = None;
            runtime.mouse_button = None;
            runtime.recording = false;
        }
    }

    /// The degraded transcription channel: voice-input ASR settings + key.
    fn transcription_channel(&self) -> Result<(crate::voiceinput::settings::VoiceSettings, String), String> {
        let text = std::fs::read_to_string(self.data_dir.join("voice-input").join("settings.json"))
            .map_err(|_| NO_ASR_NOTE.to_string())?;
        let settings: crate::voiceinput::settings::VoiceSettings =
            serde_json::from_str(&text).map_err(|_| NO_ASR_NOTE.to_string())?;
        let key = crate::voiceinput::settings::read_key("asr", &settings)?.ok_or_else(|| NO_ASR_NOTE.to_string())?;
        Ok((settings, key))
    }

    /// Spawns the record → transcribe thread; the shared handle keeps the
    /// worker in control of the stopping (silence/cap/manual finish).
    fn start_capture(&mut self, reply_id: i64, manual: bool, mic_uid: &str, ops: Sender<Op>, log: Arc<WorkerLog>) -> Result<(), String> {
        self.transcription_channel()?;
        let handle = crate::voiceinput::capture::CaptureHandle::default();
        let record_handle = handle.clone();
        let session = crate::pocket::store::uuid_v4();
        let data_dir = self.data_dir.clone();
        let mic = mic_uid.to_string();
        let capture = CaptureSession {
            handle,
            manual,
            reply_id,
            session: session.clone(),
            started: Instant::now(),
            silence_since: None,
            stopping: false,
        };
        std::thread::Builder::new()
            .name("voicecontrol-capture".into())
            .spawn(move || {
                let outcome = (|| -> Result<String, String> {
                    let samples = crate::voiceinput::capture::record(record_handle, &mic, &log)?;
                    let text = std::fs::read_to_string(data_dir.join("voice-input").join("settings.json"))
                        .map_err(|_| NO_ASR_NOTE.to_string())?;
                    let settings: crate::voiceinput::settings::VoiceSettings =
                        serde_json::from_str(&text).map_err(|_| NO_ASR_NOTE.to_string())?;
                    let key = crate::voiceinput::settings::read_key("asr", &settings)?.ok_or_else(|| NO_ASR_NOTE.to_string())?;
                    crate::voiceinput::api::transcribe_samples(&samples, &settings, &key)
                })();
                match outcome {
                    Ok(text) => {
                        let _ = ops.send(Op::TranscribeDone { session: session.clone(), ok: true, text });
                    }
                    Err(message) => {
                        let _ = ops.send(Op::TranscribeDone { session, ok: false, text: message });
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        self.capture = Some(capture);
        Ok(())
    }
}

pub struct Runtime {
    pub handle: VoiceControlHandle,
    pub hook_runtime: Arc<Mutex<hotkeys::VoiceControlHookRuntime>>,
}

pub fn spawn(data_dir: &Path, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>, voice_hook_runtime: Arc<Mutex<VoiceHookRuntime>>) -> Runtime {
    let hook_runtime = Arc::new(Mutex::new(hotkeys::VoiceControlHookRuntime::new()));
    let (sender, receiver) = channel::<Op>();
    let handle = VoiceControlHandle { sender };
    let worker_hook = hook_runtime.clone();
    let worker_handle = handle.clone();
    let root = data_dir.to_path_buf();
    std::thread::Builder::new()
        .name("voicecontrol-worker".into())
        .spawn(move || worker_loop(ControlState::open(&root), worker_handle.sender(), worker_hook, receiver, log, proxy, voice_hook_runtime))
        .expect("voicecontrol worker thread");
    Runtime { handle, hook_runtime }
}

fn worker_loop(
    mut state: ControlState,
    ops: Sender<Op>,
    hook: Arc<Mutex<hotkeys::VoiceControlHookRuntime>>,
    receiver: Receiver<Op>,
    log: Arc<WorkerLog>,
    proxy: EventLoopProxy<UserEvent>,
    voice_hook_runtime: Arc<Mutex<VoiceHookRuntime>>,
) {
    loop {
        let op = match receiver.recv_timeout(POLL_INTERVAL) {
            Ok(op) => op,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                poll_capture(&mut state);
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match op {
            Op::Ipc { id, values } => {
                if let Some(language) = values.get("language").and_then(Value::as_str) {
                    state.english = language == "en";
                }
                // None means the reply comes later (listen/interpret/record).
                let outcome = handle_ipc(&mut state, id, &values, &hook, &ops, &log, &proxy, &voice_hook_runtime);
                if let Some((ok, payload, error)) = outcome {
                    let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
                }
            }
            Op::ServerReady { base, token } => state.server = Some((base, token)),
            Op::HotkeyPressed => {
                if let Some(capture) = &state.capture {
                    if !capture.stopping {
                        capture.handle.stop.store(true, Ordering::Relaxed);
                        if let Some(capture) = state.capture.as_mut() {
                            capture.stopping = true;
                        }
                    }
                    continue;
                }
                if state.recording.is_some() || !state.enabled {
                    continue;
                }
                // Two-press flow: publish the press id; the page starts the
                // listen with it (stale presses expire in 2 s).
                let id = crate::pocket::store::uuid_v4();
                state.pending_press = Some((id.clone(), Instant::now()));
                let _ = proxy.send_event(UserEvent::VoiceControlShortcut { id });
            }
            Op::CancelRecording => {
                if let Some((session, reply_id)) = state.recording.take() {
                    let _ = session;
                    state.last_record_reply = None;
                    state.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::BridgeReply {
                        id: reply_id,
                        ok: true,
                        payload: Some(json!({"cancelled": true}).to_string()),
                        error: None,
                    });
                    let _ = proxy.send_event(UserEvent::VoiceControlChanged);
                }
            }
            Op::Recorded { key_code, modifiers, mouse_button } => {
                let Some((_, reply_id)) = state.recording.take() else { continue };
                state.last_record_reply = None;
                state.sync_hook(&hook);
                let outcome = (|| -> Result<Value, String> {
                    crate::voiceinput::settings::valid_shortcut(key_code, modifiers, mouse_button.map(|b| b as u32))?;
                    let shortcut = Shortcut { key_code, modifiers, mouse_button };
                    state.shortcut = Some(shortcut);
                    state.save()?;
                    state.sync_hook(&hook);
                    Ok(json!({ "shortcutLabel": state.shortcut.as_ref().map(Shortcut::label).unwrap_or_default() }))
                })();
                match outcome {
                    Ok(payload) => {
                        let _ = proxy.send_event(UserEvent::BridgeReply { id: reply_id, ok: true, payload: Some(payload.to_string()), error: None });
                    }
                    Err(message) => {
                        let _ = proxy.send_event(UserEvent::BridgeReply { id: reply_id, ok: false, payload: None, error: Some(message) });
                    }
                }
                let _ = proxy.send_event(UserEvent::VoiceControlChanged);
            }
            Op::RecordTimeout { session } => {
                let active = state.recording.as_ref().is_some_and(|(current, _)| *current == session);
                if active {
                    let (_, reply_id) = state.recording.take().unwrap();
                    state.last_record_reply = None;
                    state.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::BridgeReply {
                        id: reply_id,
                        ok: false,
                        payload: None,
                        error: Some("录制超时，请点击快捷键后重试。".into()),
                    });
                    let _ = proxy.send_event(UserEvent::VoiceControlChanged);
                }
            }
            Op::TranscribeDone { session, ok, text } => {
                let Some(capture) = state.capture.take() else { continue };
                if capture.session != session {
                    continue;
                }
                match ok {
                    true => {
                        let _ = proxy.send_event(UserEvent::BridgeReply {
                            id: capture.reply_id,
                            ok: true,
                            payload: Some(json!({ "text": text.trim(), "review": false }).to_string()),
                            error: None,
                        });
                    }
                    false => {
                        let _ = proxy.send_event(UserEvent::BridgeReply { id: capture.reply_id, ok: false, payload: None, error: Some(text) });
                    }
                }
                state.sync_hook(&hook);
            }
        }
        poll_capture(&mut state);
    }
}

/// Silence/cap/deadline watchdog for the active capture (Mac scheduleFinish
/// parity over Windows file transcription).
fn poll_capture(state: &mut ControlState) {
    let Some(capture) = state.capture.as_mut() else { return };
    if capture.stopping {
        return;
    }
    let elapsed = capture.started.elapsed();
    if capture.manual {
        if elapsed >= MANUAL_DEADLINE {
            capture.handle.stop.store(true, Ordering::Relaxed);
            capture.stopping = true;
        }
        return;
    }
    if capture.handle.elapsed_secs() > 0.5 && capture.handle.level() < SILENCE_LEVEL {
        let silence = capture.silence_since.get_or_insert_with(Instant::now);
        if silence.elapsed() >= SILENCE_FINISH {
            capture.handle.stop.store(true, Ordering::Relaxed);
            capture.stopping = true;
        }
    } else {
        capture.silence_since = None;
    }
    if elapsed >= AUTO_FINISH_CAP {
        capture.handle.stop.store(true, Ordering::Relaxed);
        capture.stopping = true;
    }
}

fn handle_ipc(
    state: &mut ControlState,
    id: i64,
    values: &Value,
    hook: &Arc<Mutex<hotkeys::VoiceControlHookRuntime>>,
    ops: &Sender<Op>,
    log: &Arc<WorkerLog>,
    proxy: &EventLoopProxy<UserEvent>,
    voice_hook_runtime: &Arc<Mutex<VoiceHookRuntime>>,
) -> Option<(bool, Option<String>, Option<String>)> {
    let op = values.get("op").and_then(Value::as_str).unwrap_or_default().to_string();
    match op.as_str() {
        "status" => Some((true, Some(state.snapshot().to_string()), None)),
        "cancel" => {
            if let Some(capture) = state.capture.take() {
                capture.handle.stop.store(true, Ordering::Relaxed);
                let _ = proxy.send_event(UserEvent::BridgeReply {
                    id: capture.reply_id,
                    ok: true,
                    payload: Some(json!({ "cancelled": true }).to_string()),
                    error: None,
                });
                state.sync_hook(hook);
            }
            Some((true, Some("true".to_string()), None))
        }
        "finish" => {
            if let Some(capture) = state.capture.as_mut() {
                if !capture.stopping {
                    capture.handle.stop.store(true, Ordering::Relaxed);
                    capture.stopping = true;
                }
            }
            Some((true, Some("true".to_string()), None))
        }
        "enable" => {
            let Some(enabled) = values.get("enabled").and_then(Value::as_bool) else {
                return Some((false, None, Some("Invalid setting".into())));
            };
            if !enabled && state.capture.take().is_some() {
                // A live capture is cancelled without a reply (the page sent it).
                state.sync_hook(hook);
            }
            state.enabled = enabled;
            match state.save() {
                Ok(()) => {
                    state.sync_hook(hook);
                    Some((true, Some(state.snapshot().to_string()), None))
                }
                Err(error) => Some((false, None, Some(error))),
            }
        }
        "recordShortcut" => {
            if state.capture.is_some() || state.recording.is_some() {
                return Some((false, None, Some("请先结束当前操作。".into())));
            }
            let session = crate::pocket::store::uuid_v4();
            state.recording = Some((session.clone(), id));
            state.last_record_reply = Some(id);
            state.sync_hook(hook);
            let _ = proxy.send_event(UserEvent::VoiceControlChanged);
            let watcher = proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(RECORD_TIMEOUT);
                let _ = watcher.send_event(UserEvent::VoiceControlRecordTimeout { session });
            });
            None
        }
        "clearShortcut" => {
            if state.capture.is_some() || state.recording.is_some() {
                return Some((false, None, Some("请先结束当前操作。".into())));
            }
            state.shortcut = None;
            match state.save() {
                Ok(()) => {
                    state.sync_hook(hook);
                    Some((true, Some(state.snapshot().to_string()), None))
                }
                Err(error) => Some((false, None, Some(error))),
            }
        }
        "setInputShortcut" => {
            let name = values.get("value").and_then(Value::as_str).unwrap_or_default();
            let parsed = parse_named_shortcut(name)
                .map_err(|_| "无法设置这个快捷键。请使用按键名，例如 Q 或 Control+Shift+Q。".to_string())
                .and_then(|(vk, mods)| {
                    crate::voiceinput::settings::valid_shortcut(vk, mods, None).map(|_| (vk, mods))
                });
            let Ok((vk, mods)) = parsed else { return Some((false, None, Some("无法设置这个快捷键。请使用按键名，例如 Q 或 Control+Shift+Q。".into()))) };
            match patch_voice_input_shortcut(&state.data_dir, vk, mods) {
                Ok(()) => {
                    let mut runtime = voice_hook_runtime.lock().unwrap();
                    runtime.key_vk = Some(vk);
                    runtime.key_modifiers = mods;
                    runtime.mouse_button = None;
                    drop(runtime);
                    Some((true, Some(json!({ "shortcutLabel": chord_label(vk, mods) }).to_string()), None))
                }
                Err(error) => Some((false, None, Some(error))),
            }
        }
        "listen" => {
            let shortcut_id = values.get("shortcutID").and_then(Value::as_str).map(str::to_owned);
            if let Some(requested) = &shortcut_id {
                let valid = state
                    .pending_press
                    .as_ref()
                    .is_some_and(|(pending, at)| pending == requested && at.elapsed() < PENDING_PRESS_TTL);
                if !valid {
                    return Some((true, Some(json!({ "cancelled": true }).to_string()), None));
                }
            }
            state.pending_press = None;
            if !state.enabled || state.capture.is_some() || state.recording.is_some() {
                return Some((false, None, Some("请先开启语音控制，并结束当前正在进行的录音或操作。".into())));
            }
            if state.server.is_none() {
                return Some((false, None, Some("服务尚未就绪，请稍后重试。".into())));
            }
            if let Err(message) = state.transcription_channel() {
                return Some((false, None, Some(message)));
            }
            let mic_uid = std::fs::read_to_string(state.data_dir.join("voice-input").join("settings.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.get("microphoneUID").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default();
            match state.start_capture(id, shortcut_id.is_some(), &mic_uid, ops.clone(), log.clone()) {
                Ok(()) => {
                    // The session id lives in the thread closure; mirror it here
                    // by regenerating (the thread owns its own copy).
                    None
                }
                Err(message) => Some((false, None, Some(message))),
            }
        }
        "interpret" => {
            let text = values.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
            let catalog = values.get("catalog").and_then(Value::as_str).unwrap_or_default().to_string();
            let page = values.get("page").and_then(Value::as_str).unwrap_or_default().to_string();
            let language = if state.english { "en" } else { "zh-CN" };
            let Some((base, token)) = state.server.clone() else {
                return Some((false, None, Some("服务尚未就绪，请稍后重试。".into())));
            };
            let proxy = proxy.clone();
            std::thread::spawn(move || {
                let body = json!({ "op": "voiceControl", "text": text, "catalog": catalog, "page": page, "language": language });
                let outcome = server_call(&base, &token, &body, Duration::from_secs(120));
                match outcome {
                    Ok(result) => {
                        let plan = result.get("plan").and_then(Value::as_str).unwrap_or_default().to_string();
                        let _ = proxy.send_event(UserEvent::BridgeReply {
                            id,
                            ok: true,
                            payload: Some(json!({ "plan": plan }).to_string()),
                            error: None,
                        });
                    }
                    Err(message) => {
                        let _ = proxy.send_event(UserEvent::BridgeReply { id, ok: false, payload: None, error: Some(message) });
                    }
                }
            });
            None
        }
        _ => Some((false, None, Some("未知操作。".into()))),
    }
}

/// Patches the voice-input settings file (Value-level: unknown fields stay).
fn patch_voice_input_shortcut(data_dir: &Path, key_code: u16, modifiers: u64) -> Result<(), String> {
    let path = data_dir.join("voice-input").join("settings.json");
    let text = std::fs::read_to_string(&path).map_err(|_| "未找到语音输入设置。".to_string())?;
    let mut value: Value = serde_json::from_str(&text).map_err(|_| "语音输入设置无法解析。".to_string())?;
    value["shortcutKeyCode"] = json!(key_code);
    value["shortcutModifiers"] = json!(modifiers);
    value["shortcutMouseButton"] = Value::Null;
    value["shortcutMouseModifiers"] = Value::Null;
    let bytes = serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&temporary, &path).map_err(|e| e.to_string())
}

/// One blocking /api/selection round trip (assist::server_call parity).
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
                let message = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|value| value.get("error").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_else(|| text.chars().take(120).collect());
                format!("请求失败（HTTP {status}）：{message}")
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
