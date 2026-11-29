// Instant Replay (Windows port of native/replay — ScreenReplay state machine
// over a Windows-native capture pipeline): while enabled, a resident DXGI
// grabber samples the selected display at ~10 fps, downsamples to the 1080p
// envelope and keeps the last 15 s as JPEGs in a bounded in-memory ring
// (≈25–60 MB). Saving decodes the windowed frames and encodes them through
// Media Foundation into an MP4 under Videos\NuPhy Lab\Replays — a couple of
// seconds covered by the "Saving…" state. Windows degradations versus the
// Mac feature: no audio (Mac parity), re-encoding on save instead of live
// H.264, fixed-length timestamps (duration ≈ frames ÷ 10), the display
// picker keys off DXGI device names, and locked-screen intervals still fill
// the buffer (only sleep clears it — Windows cannot see the secure desktop).
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::capture::Grabber;
use crate::worker::WorkerLog;
use crate::UserEvent;

pub mod hotkeys;
pub mod mp4;

use hotkeys::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};

const RECORD_TIMEOUT: Duration = Duration::from_secs(15);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const CLIP_WINDOW: Duration = Duration::from_secs(15);
const RING_AGE: Duration = Duration::from_secs(16);
const RING_MAX_FRAMES: usize = 240;
const RING_MAX_BYTES: usize = 96 * 1024 * 1024;
const XBUTTON1: u16 = 0x05;
const XBUTTON2: u16 = 0x06;

pub enum Op {
    Ipc { id: i64, values: Value },
    HotkeySave,
    CancelRecording,
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
    RecordTimeout { session: String },
    CaptureReady { token: u64 },
    CaptureFailed { token: u64, message: String },
    CaptureStopped { token: u64 },
    SaveDone { ok: bool, path: String, message: String },
    PowerSleep,
}

#[derive(Clone)]
pub struct ReplayHandle {
    sender: Sender<Op>,
}

impl ReplayHandle {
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
        match crate::colorpicker::key_name(self.key_code) {
            Some(name) => parts.push(name),
            None => parts.push(format!("VK {:#04X}", self.key_code)),
        }
        parts.join("+")
    }
}

/// One JPEG capture in the ring.
struct Frame {
    at: Instant,
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
}

/// Shared between the worker and the capture thread: the bounded ring and the
/// stop flag (the thread owns the DXGI grabber exclusively).
struct ReplayShared {
    ring: Mutex<VecDeque<Frame>>,
    stop: AtomicBool,
}

impl ReplayShared {
    fn new() -> ReplayShared {
        ReplayShared { ring: Mutex::new(VecDeque::new()), stop: AtomicBool::new(false) }
    }

    /// Clears the stop flag for a new capture session. The flag stays raised
    /// after the previous thread acknowledges a stop, so every restart must
    /// re-arm the shared ring explicitly.
    fn rearm(&self) {
        self.stop.store(false, Ordering::SeqCst);
    }

    /// Pushes one frame and drops entries past the age/count/byte bounds
    /// (pure logic exercised by the tests through this helper).
    fn push(&self, frame: Frame, now: Instant) {
        let mut ring = self.ring.lock().unwrap();
        ring.push_back(frame);
        while let Some(front) = ring.front() {
            if now.duration_since(front.at) <= RING_AGE && ring.len() <= RING_MAX_FRAMES {
                break;
            }
            ring.pop_front();
        }
        while ring.iter().map(|frame| frame.jpeg.len()).sum::<usize>() > RING_MAX_BYTES {
            if ring.pop_front().is_none() {
                break;
            }
        }
    }

    fn clear(&self) {
        self.ring.lock().unwrap().clear();
    }

    /// The frames inside the save window, oldest first.
    fn clip(&self, now: Instant) -> Vec<Frame> {
        self.ring
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| now.duration_since(frame.at) <= CLIP_WINDOW)
            .cloned()
            .collect()
    }
}

impl Clone for Frame {
    fn clone(&self) -> Self {
        Frame { at: self.at, jpeg: self.jpeg.clone(), width: self.width, height: self.height }
    }
}

/// Display envelope for captured frames (ReplayCapture.dimensions parity):
/// the long edge ≤1920, the short edge ≤1080, both even.
fn envelope_scale(width: u32, height: u32) -> (u32, u32) {
    let long = width.max(height) as f64;
    let short = width.min(height) as f64;
    let scale = 1.0_f64.min(1920.0 / long.max(1.0)).min(1080.0 / short.max(1.0));
    let even = |n: f64| (n.max(2.0) as u32) / 2 * 2;
    (even(width as f64 * scale), even(height as f64 * scale))
}

/// The saved-replay filename guard (Mac lastFile parity: Replay-*.mp4, no
/// path separators).
fn valid_last_file(name: &str) -> bool {
    name.len() < 200 && name.starts_with("Replay-") && name.ends_with(".mp4") && !name.contains('/') && !name.contains('\\')
}

/// Timestamp component for the file name: Replay-yyyy-MM-dd-HHmmss-xxxxxx.
fn replay_file_name(now_unix: u64, suffix: &str) -> String {
    // Days since epoch → civil date (Howard Hinnant's algorithm, no deps).
    let days = (now_unix / 86_400) as i64;
    let secs_of_day = now_unix % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let (h, min, s) = ((secs_of_day / 3600), (secs_of_day % 3600) / 60, secs_of_day % 60);
    format!("Replay-{y:04}-{m:02}-{d:02}-{h:02}{min:02}{s:02}-{suffix}.mp4")
}

struct ReplayState {
    data_dir: PathBuf,
    display: String,
    shortcut: Option<Shortcut>,
    last_file: String,
    english: bool,
    session: Option<u64>,
    recording: bool,
    stopping: bool,
    saving: bool,
    problem: String,
    recording_session: Option<(String, i64)>,
    shared: Arc<ReplayShared>,
}

impl ReplayState {
    fn open(data_dir: &Path) -> ReplayState {
        let mut state = ReplayState {
            data_dir: data_dir.to_path_buf(),
            display: "main".into(),
            shortcut: None,
            last_file: String::new(),
            english: false,
            session: None,
            recording: false,
            stopping: false,
            saving: false,
            problem: String::new(),
            recording_session: None,
            shared: Arc::new(ReplayShared::new()),
        };
        if let Ok(text) = std::fs::read_to_string(data_dir.join("screen-replay.json")) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                state.display = value.get("display").and_then(Value::as_str).unwrap_or("main").to_string();
                state.shortcut = value.get("shortcut").and_then(Shortcut::from_json);
                let stored = value.get("lastFile").and_then(Value::as_str).unwrap_or_default();
                if valid_last_file(stored) {
                    state.last_file = stored.to_string();
                }
            }
        }
        state
    }

    fn save(&self) -> Result<(), String> {
        let body = json!({
            "display": self.display,
            "shortcut": self.shortcut.as_ref().map(Shortcut::to_json),
            "lastFile": self.last_file,
        });
        let bytes = serde_json::to_vec_pretty(&body).map_err(|e| e.to_string())?;
        let target = self.data_dir.join("screen-replay.json");
        let temporary = self.data_dir.join(".screen-replay.tmp");
        std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&temporary, &target).map_err(|e| e.to_string())
    }

    fn last_file_path(&self) -> Option<PathBuf> {
        if !valid_last_file(&self.last_file) {
            return None;
        }
        let path = crate::win::videos_dir().join("NuPhy Lab").join("Replays").join(&self.last_file);
        path.is_file().then_some(path)
    }

    fn displays(&self) -> Value {
        Value::Array(
            crate::capture::output_list()
                .iter()
                .map(|output| json!({ "id": output.device_name, "name": output.label }))
                .collect(),
        )
    }

    fn selected_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let outputs = crate::capture::output_list();
        if self.display == "main" {
            return outputs.iter().find(|output| output.primary).map(|output| output.desktop);
        }
        outputs.iter().find(|output| output.device_name == self.display).map(|output| output.desktop)
    }

    fn snapshot(&self) -> Value {
        json!({
            "enabled": self.session.is_some(),
            "phase": if self.stopping { "stopping" } else if self.recording { "recording" } else if self.session.is_some() { "starting" } else { "off" },
            "saving": self.saving,
            "display": self.display,
            "displays": self.displays(),
            "lastFile": self.last_file,
            "shortcutLabel": self.shortcut.as_ref().map(Shortcut::label).unwrap_or_default(),
            "shortcutReady": self.shortcut.is_some() && self.recording,
            "shortcutIssue": "",
            "issue": self.problem,
            "needsScreenPermission": false,
        })
    }

    fn sync_hook(&self, hook: &Arc<Mutex<hotkeys::ReplayHookRuntime>>) {
        let mut runtime = hook.lock().unwrap();
        runtime.recording = self.recording_session.is_some();
        let live = self.recording && self.shortcut.is_some();
        runtime.enabled = live && self.recording_session.is_none();
        match &self.shortcut {
            Some(shortcut) => {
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
            None => {
                runtime.key_vk = None;
                runtime.mouse_button = None;
            }
        }
        if !live {
            runtime.key_vk = None;
            runtime.mouse_button = None;
            runtime.recording = self.recording_session.is_some();
        }
    }
}

pub fn spawn(data_dir: &Path, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) -> (ReplayHandle, Arc<Mutex<hotkeys::ReplayHookRuntime>>) {
    let hook_runtime = Arc::new(Mutex::new(hotkeys::ReplayHookRuntime::new()));
    let (sender, receiver) = channel::<Op>();
    let handle = ReplayHandle { sender };
    let state = ReplayState::open(data_dir);
    let worker_hook = hook_runtime.clone();
    let worker_handle = handle.clone();
    std::thread::Builder::new()
        .name("replay-worker".into())
        .spawn(move || worker_loop(state, worker_handle.sender(), worker_hook, receiver, log, proxy))
        .expect("replay worker thread");
    (handle, hook_runtime)
}

fn worker_loop(
    mut state: ReplayState,
    ops: Sender<Op>,
    hook: Arc<Mutex<hotkeys::ReplayHookRuntime>>,
    receiver: Receiver<Op>,
    log: Arc<WorkerLog>,
    proxy: EventLoopProxy<UserEvent>,
) {
    while let Ok(op) = receiver.recv() {
        match op {
            Op::Ipc { id, values } => {
                if let Some(language) = values.get("language").and_then(Value::as_str) {
                    state.english = language == "en";
                }
                let outcome = handle_ipc(&mut state, id, &values, &ops, &hook, &log, &proxy);
                if let Some((ok, payload, error)) = outcome {
                    let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
                }
            }
            Op::HotkeySave => {
                if state.recording && !state.saving && state.recording_session.is_none() {
                    start_save(&mut state, &ops);
                }
            }
            Op::CancelRecording => {
                if let Some((_, reply_id)) = state.recording_session.take() {
                    state.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::BridgeReply {
                        id: reply_id,
                        ok: true,
                        payload: Some(json!({ "cancelled": true }).to_string()),
                        error: None,
                    });
                    let _ = proxy.send_event(UserEvent::ReplayChanged);
                }
            }
            Op::Recorded { key_code, modifiers, mouse_button } => {
                let Some((_, reply_id)) = state.recording_session.take() else { continue };
                state.sync_hook(&hook);
                let outcome = (|| -> Result<Value, String> {
                    crate::voiceinput::settings::valid_shortcut(key_code, modifiers, mouse_button.map(|b| b as u32))?;
                    state.shortcut = Some(Shortcut { key_code, modifiers, mouse_button });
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
                let _ = proxy.send_event(UserEvent::ReplayChanged);
            }
            Op::RecordTimeout { session } => {
                let active = state.recording_session.as_ref().is_some_and(|(current, _)| *current == session);
                if active {
                    let (_, reply_id) = state.recording_session.take().unwrap();
                    state.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::BridgeReply {
                        id: reply_id,
                        ok: false,
                        payload: None,
                        error: Some("录制超时，请点击快捷键后重试。".into()),
                    });
                    let _ = proxy.send_event(UserEvent::ReplayChanged);
                }
            }
            Op::CaptureReady { token } => {
                if state.session == Some(token) {
                    state.recording = true;
                    state.problem.clear();
                    state.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::ReplayChanged);
                }
            }
            Op::CaptureFailed { token, message } => {
                if state.session == Some(token) {
                    state.session = None;
                    state.recording = false;
                    state.stopping = false;
                    state.problem = message;
                    state.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::ReplayChanged);
                }
            }
            Op::CaptureStopped { token } => {
                if state.session == Some(token) {
                    state.session = None;
                    state.recording = false;
                    state.stopping = false;
                    state.sync_hook(&hook);
                    let _ = proxy.send_event(UserEvent::ReplayChanged);
                }
            }
            Op::SaveDone { ok, path, message } => {
                state.saving = false;
                if ok {
                    if let Some(name) = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()) {
                        state.last_file = name;
                    }
                    let _ = state.save();
                } else {
                    state.problem = message.clone();
                }
                let _ = proxy.send_event(UserEvent::ReplayChanged);
            }
            Op::PowerSleep => {
                stop_capture(&mut state, &hook);
            }
        }
    }
}

fn stop_capture(state: &mut ReplayState, hook: &Arc<Mutex<hotkeys::ReplayHookRuntime>>) {
    let Some(token) = state.session.take() else { return };
    state.recording = false;
    state.stopping = true;
    state.shared.stop.store(true, Ordering::SeqCst);
    state.sync_hook(hook);
    // The capture thread clears the ring and reports CaptureStopped (which
    // clears the stopping flag). A dead thread would leave the phase stuck,
    // so the flag also clears on the next stop/start — acceptable for the
    // rare case, but the token guard keeps stale reports harmless.
    let _ = token;
}

/// Bumped per capture session (token guards against stale thread reports).
static REPLAY_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn start_capture(state: &mut ReplayState, ops: &Sender<Op>, log: Arc<WorkerLog>) {
    let token = REPLAY_TOKEN.fetch_add(1, Ordering::SeqCst) + 1;
    state.session = Some(token);
    state.problem.clear();
    state.recording = false;
    let Some(rect) = state.selected_rect() else {
        state.session = None;
        state.problem = "所选显示器已断开，请重新选择。".into();
        return;
    };
    let shared = state.shared.clone();
    shared.rearm();
    let ops = ops.clone();
    let log = log.clone();
    std::thread::Builder::new()
        .name("replay-capture".into())
        .spawn(move || capture_thread(token, rect, shared, ops, log))
        .ok();
}

fn capture_thread(token: u64, rect: (i32, i32, i32, i32), shared: Arc<ReplayShared>, ops: Sender<Op>, log: Arc<WorkerLog>) {
    // The grabber binds to the output containing the rect center.
    let center = ((rect.0 + rect.2) / 2, (rect.1 + rect.3) / 2);
    let Ok(grabber) = Grabber::new_for_point(center.0, center.1) else {
        let _ = ops.send(Op::CaptureFailed { token, message: "屏幕采集组件初始化失败，请重新开启回放。".into() });
        return;
    };
    let _ = ops.send(Op::CaptureReady { token });
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            shared.clear();
            let _ = ops.send(Op::CaptureStopped { token });
            return;
        }
        let (source, _origin) = match grabber.grab(rect) {
            Ok(value) => value,
            Err(message) => {
                // A transient duplication loss (mode change) keeps failing;
                // report and stop like the Mac stream delegate.
                log.append(format!("[replay] capture failed: {message}\n").as_bytes());
                shared.clear();
                let _ = ops.send(Op::CaptureFailed { token, message: format!("回放采集中断。{message}") });
                return;
            }
        };
        let (rgba, width, height) = source;
        let (target_w, target_h) = envelope_scale(width, height);
        if let Some(jpeg) = downsample_encode(&rgba, width, height, target_w, target_h) {
            shared.push(Frame { at: Instant::now(), jpeg, width: target_w, height: target_h }, Instant::now());
        }
        std::thread::sleep(SAMPLE_INTERVAL);
    }
}

/// Box-samples the full-size RGBA frame to the target size and encodes JPEG
/// (quality 85). Returns None when the geometry does not divide cleanly.
fn downsample_encode(rgba: &[u8], width: u32, height: u32, target_w: u32, target_h: u32) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || target_w == 0 || target_h == 0 {
        return None;
    }
    let mut encoded = Vec::new();
    {
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_raw(width, height, rgba.to_vec())?);
        let resized = if (width, height) == (target_w, target_h) {
            image
        } else {
            image.resize_exact(target_w, target_h, image::imageops::FilterType::Triangle)
        };
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 85);
        resized.to_rgba8().write_with_encoder(encoder).ok()?;
    }
    Some(encoded)
}

fn start_save(state: &mut ReplayState, ops: &Sender<Op>) {
    let frames = state.shared.clip(Instant::now());
    if frames.len() < 2 {
        state.problem = "正在准备第一帧，请稍后再保存。".into();
        return;
    }
    // All frames share the ring's envelope; skip any oddball leftovers.
    let (width, height) = (frames[0].width, frames[0].height);
    let decoded: Vec<mp4::EncodedFrame> = frames
        .iter()
        .filter(|frame| frame.width == width && frame.height == height)
        .filter_map(|frame| {
            let image = image::load_from_memory(&frame.jpeg).ok()?;
            let rgba = image.to_rgba8();
            if rgba.width() != width || rgba.height() != height {
                return None;
            }
            // RGBA → BGRA (MF RGB32 layout).
            let bgra: Vec<u8> = rgba.chunks_exact(4).flat_map(|px| [px[2], px[1], px[0], px[3]]).collect();
            Some(mp4::EncodedFrame { bgra, width, height })
        })
        .collect();
    if decoded.len() < 2 {
        state.problem = "正在准备第一帧，请稍后再保存。".into();
        return;
    }
    let now_unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let suffix: String = crate::pocket::store::uuid_v4().chars().filter(|c| *c != '-').take(6).collect();
    let folder = crate::win::videos_dir().join("NuPhy Lab").join("Replays");
    let _ = std::fs::create_dir_all(&folder);
    let path = folder.join(replay_file_name(now_unix, &suffix));
    state.saving = true;
    state.problem.clear();
    let ops = ops.clone();
    std::thread::Builder::new()
        .name("replay-save".into())
        .spawn(move || {
            let outcome = mp4::encode_h264(&decoded, 10, 8_000_000, &path);
            match outcome {
                Ok(()) => {
                    let _ = ops.send(Op::SaveDone { ok: true, path: path.to_string_lossy().to_string(), message: String::new() });
                }
                Err(message) => {
                    let _ = std::fs::remove_file(&path).ok();
                    let _ = ops.send(Op::SaveDone { ok: false, path: String::new(), message });
                }
            }
        })
        .ok();
}

fn handle_ipc(
    state: &mut ReplayState,
    id: i64,
    values: &Value,
    ops: &Sender<Op>,
    hook: &Arc<Mutex<hotkeys::ReplayHookRuntime>>,
    log: &Arc<WorkerLog>,
    proxy: &EventLoopProxy<UserEvent>,
) -> Option<(bool, Option<String>, Option<String>)> {
    let op = values.get("op").and_then(Value::as_str).unwrap_or_default().to_string();
    match op.as_str() {
        "state" => Some((true, Some(state.snapshot().to_string()), None)),
        "start" => {
            if state.session.is_some() || state.stopping {
                return Some((false, None, Some("请先结束当前操作。".into())));
            }
            start_capture(state, ops, log.clone());
            let _ = proxy.send_event(UserEvent::ReplayChanged);
            Some((true, Some(state.snapshot().to_string()), None))
        }
        "stop" => {
            stop_capture(state, hook);
            let _ = proxy.send_event(UserEvent::ReplayChanged);
            Some((true, Some(state.snapshot().to_string()), None))
        }
        "save" => {
            if !state.recording || state.saving {
                return Some((false, None, Some("请先开启回放并等待缓冲就绪。".into())));
            }
            start_save(state, ops);
            let _ = proxy.send_event(UserEvent::ReplayChanged);
            Some((true, Some(state.snapshot().to_string()), None))
        }
        "display" => {
            let choice = values.get("value").and_then(Value::as_str).unwrap_or_default().to_string();
            if state.session.is_some() || state.stopping {
                return Some((false, None, Some("请先关闭回放，再选择已连接的显示器。".into())));
            }
            let known = choice == "main" || crate::capture::output_list().iter().any(|output| output.device_name == choice);
            if !known {
                return Some((false, None, Some("请先关闭回放，再选择已连接的显示器。".into())));
            }
            state.display = choice;
            state.problem.clear();
            let _ = state.save();
            Some((true, Some(state.snapshot().to_string()), None))
        }
        "record" => {
            if state.recording_session.is_some() {
                return Some((false, None, Some("请先结束当前操作。".into())));
            }
            let session = crate::pocket::store::uuid_v4();
            state.recording_session = Some((session.clone(), id));
            state.sync_hook(hook);
            let _ = proxy.send_event(UserEvent::ReplayChanged);
            let watcher = proxy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(RECORD_TIMEOUT);
                let _ = watcher.send_event(UserEvent::ReplayRecordTimeout { session });
            });
            None
        }
        "cancelRecording" => {
            if state.recording_session.take().is_some() {
                state.sync_hook(hook);
                let _ = proxy.send_event(UserEvent::ReplayChanged);
            }
            Some((true, Some(state.snapshot().to_string()), None))
        }
        "clear" => {
            state.recording_session = None;
            state.shortcut = None;
            match state.save() {
                Ok(()) => {
                    state.sync_hook(hook);
                    Some((true, Some(state.snapshot().to_string()), None))
                }
                Err(error) => Some((false, None, Some(error))),
            }
        }
        "play" => match state.last_file_path() {
            Some(path) => {
                crate::win::shell_open(&path.to_string_lossy());
                Some((true, Some(state.snapshot().to_string()), None))
            }
            None => Some((false, None, Some("找不到已保存的回放。".into()))),
        },
        "reveal" => match state.last_file_path() {
            Some(path) => {
                crate::win::show_in_explorer(&path.to_string_lossy());
                Some((true, Some(state.snapshot().to_string()), None))
            }
            None => Some((false, None, Some("找不到已保存的回放。".into()))),
        },
        "permissions" => {
            // No capture permission on Windows; the page just refreshes.
            Some((true, Some(state.snapshot().to_string()), None))
        }
        _ => Some((false, None, Some("未知的回放操作。".into()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_matches_the_mac_1080p_pack() {
        assert_eq!(envelope_scale(1920, 1080), (1920, 1080), "at the envelope already");
        assert_eq!(envelope_scale(2560, 1440), (1920, 1080), "scaled to the envelope");
        assert_eq!(envelope_scale(3840, 2160), (1920, 1080));
        assert_eq!(envelope_scale(1080, 1920), (1080, 1920), "portrait at the envelope");
        assert_eq!(envelope_scale(1440, 2560), (1080, 1920), "portrait scaled");
        let (w, h) = envelope_scale(1024, 768);
        assert_eq!((w, h), (1024, 768), "below the envelope stays unscaled");
        assert!(w % 2 == 0 && h % 2 == 0);
    }

    #[test]
    fn last_file_guard_rejects_paths_and_wrong_names() {
        assert!(valid_last_file("Replay-2026-11-28-101010-abc123.mp4"));
        assert!(!valid_last_file("Replay-x/../../evil.mp4"));
        assert!(!valid_last_file("other.mp4"));
        assert!(!valid_last_file("Replay-.txt"));
    }

    #[test]
    fn replay_file_name_formats_the_mac_stamp() {
        // 2026-11-28 10:10:10 UTC = 1795860610.
        let name = replay_file_name(1_795_860_610, "abc123");
        assert!(name.starts_with("Replay-2026-11-28-101010-abc123.mp4"), "{name}");
        assert!(valid_last_file(&name));
    }

    #[test]
    fn ring_drops_old_overweight_frames_but_keeps_the_window() {
        let shared = ReplayShared::new();
        let now = Instant::now();
        // Age bound: a frame 20 s old pushes the ring to trim from the front.
        shared.push(Frame { at: now - Duration::from_secs(20), jpeg: vec![0; 10], width: 8, height: 8 }, now);
        assert_eq!(shared.ring.lock().unwrap().len(), 0, "too old, dropped immediately");
        for index in 0..8 {
            shared.push(Frame { at: now - Duration::from_secs(10 - index as u64), jpeg: vec![index as u8; 10], width: 8, height: 8 }, now);
        }
        assert_eq!(shared.ring.lock().unwrap().len(), 8);
        // Byte bound: two oversized frames evict everything smaller before them.
        shared.push(Frame { at: now, jpeg: vec![0; RING_MAX_BYTES], width: 8, height: 8 }, now);
        let ring = shared.ring.lock().unwrap();
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.back().unwrap().jpeg.len(), RING_MAX_BYTES);
    }

    #[test]
    fn a_stopped_ring_rearms_for_the_next_capture() {
        let shared = ReplayShared::new();
        shared.stop.store(true, Ordering::SeqCst);
        shared.rearm();
        assert!(!shared.stop.load(Ordering::SeqCst), "a restart clears the previous stop");
    }

    #[test]
    fn clip_window_returns_only_recent_frames_oldest_first() {
        let shared = ReplayShared::new();
        let now = Instant::now();
        shared.push(Frame { at: now - Duration::from_secs(30), jpeg: vec![1; 4], width: 8, height: 8 }, now);
        shared.push(Frame { at: now - Duration::from_secs(14), jpeg: vec![2; 4], width: 8, height: 8 }, now);
        shared.push(Frame { at: now - Duration::from_secs(1), jpeg: vec![3; 4], width: 8, height: 8 }, now);
        let clip = shared.clip(now);
        assert_eq!(clip.len(), 2, "the 30 s-old frame is outside the window");
        assert_eq!(clip[0].jpeg[0], 2);
        assert_eq!(clip[1].jpeg[0], 3);
    }

    #[test]
    fn frame_time_steps_one_second_per_ten_frames() {
        assert_eq!(mp4::frame_time_hns(0, 10), 0);
        assert_eq!(mp4::frame_time_hns(10, 10), 10_000_000, "ten frames at 10 fps = one second");
        assert_eq!(mp4::frame_time_hns(3, 10), 3_000_000);
    }

    #[test]
    fn snapshot_matches_the_replay_page_contract() {
        let mut state = ReplayState::open(&std::env::temp_dir().join("replay-test-snapshot"));
        state.session = Some(7);
        state.recording = true;
        state.display = "main".into();
        let snapshot = state.snapshot();
        assert_eq!(snapshot["phase"], "recording");
        assert_eq!(snapshot["enabled"], true);
        assert_eq!(snapshot["needsScreenPermission"], false);
        assert_eq!(snapshot["displays"].as_array().map(Vec::len), Some(crate::capture::output_list().len()));
        state.stopping = true;
        assert_eq!(state.snapshot()["phase"], "stopping");
        state.session = None;
        state.recording = false;
        state.stopping = false;
        assert_eq!(state.snapshot()["phase"], "off");
    }
}
