// Key Buddy worker (Mac KeyBuddy + KeyBuddyGallery parity): settings, the
// cat gallery (five presets + vision-generated custom cat), the bridge ops
// and the event tap routing. The desktop window itself lives on the UI
// thread (keybuddy::window::BuddyWindow); the worker drives it through
// UserEvents that end in evaluate_script calls.

pub mod appearance;
pub mod hotkeys;
pub mod keys;
pub mod window;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;
use crate::WorkerLog;

use appearance::Appearance;
use hotkeys::BuddyHookRuntime;

pub type SharedCore = Arc<Mutex<BuddyCore>>;
pub type SharedHook = Arc<Mutex<BuddyHookRuntime>>;

fn zh_en(zh: &str, en: &str) -> String {
    format!("{zh} / {en}")
}

#[derive(Clone)]
pub struct Settings {
    pub enabled: bool,
    pub position: String,
    pub size: String,
    pub hidden: bool,
}

#[derive(Clone)]
pub struct Saved {
    pub active: String,
    pub custom: Option<Appearance>,
}

pub struct BuddyPhoto {
    pub png: Vec<u8>,
    pub thumbnail: String,
}

pub struct BuddyCore {
    root: PathBuf,
    pub settings: Settings,
    pub saved: Saved,
    pub draft: Option<Appearance>,
    pub preview: Option<String>,
    pub photo: Option<BuddyPhoto>,
    pub generating: bool,
    pub added: bool,
    server: Option<(String, String)>,
}

pub enum Op {
    Ipc { id: i64, op: String, values: Value },
    Key { vk: u16, extended: bool, down: bool },
    PointerMove { x: i32, y: i32 },
    PointerClick { x: i32, y: i32 },
    AiAnswer { result: Result<String, String> },
}

#[derive(Clone)]
pub struct BuddyHandle {
    sender: Sender<Op>,
}

impl BuddyHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
    }

    /// A clone of the op channel for the hook thread.
    pub fn sender(&self) -> Sender<Op> {
        self.sender.clone()
    }
}

pub struct BuddyRuntime {
    pub handle: BuddyHandle,
    pub hook_runtime: SharedHook,
}

pub fn spawn(data_dir: &Path, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) -> BuddyRuntime {
    let root = data_dir.join("key-buddy");
    let _ = std::fs::create_dir_all(&root);
    let (settings, saved) = load(&root);
    let added = membership(data_dir);
    let core = Arc::new(Mutex::new(BuddyCore {
        root: root.clone(),
        settings,
        saved,
        draft: None,
        preview: None,
        photo: None,
        generating: false,
        added,
        server: None,
    }));
    let hook_runtime: SharedHook = Arc::new(Mutex::new(BuddyHookRuntime::new()));
    let (sender, receiver) = channel::<Op>();
    let worker_core = core.clone();
    let worker_proxy = proxy.clone();
    let worker_sender = sender.clone();
    std::thread::Builder::new()
        .name("keybuddy-worker".into())
        .spawn(move || worker_loop(worker_core, worker_proxy, receiver, worker_sender, log.clone()))
        .expect("key buddy worker thread");
    BuddyRuntime { handle: BuddyHandle { sender }, hook_runtime }
}

fn worker_loop(core: SharedCore, proxy: EventLoopProxy<UserEvent>, receiver: Receiver<Op>, sender: Sender<Op>, log: Arc<WorkerLog>) {
    while let Ok(op) = receiver.recv() {
        match op {
            Op::Ipc { id, op, values } => {
                let mut guard = core.lock().unwrap();
                handle_ipc(&mut guard, id, &op, &values, &proxy, &sender);
                let _ = log;
            }
            Op::Key { vk, extended, down } => {
                let Some(code) = keys::vk_to_code(vk, extended) else { continue };
                let script = format!("window.__keyBuddy && window.__keyBuddy.key({code:?},{down})");
                let _ = proxy.send_event(UserEvent::KeyBuddyCommand { script });
            }
            Op::PointerMove { x, y } => {
                let (nx, ny) = normalize(x, y);
                let script = format!("window.__keyBuddy && window.__keyBuddy.pointer({nx:.4},{ny:.4},false)");
                let _ = proxy.send_event(UserEvent::KeyBuddyCommand { script });
            }
            Op::PointerClick { x, y } => {
                let (nx, ny) = normalize(x, y);
                let script = format!("window.__keyBuddy && window.__keyBuddy.pointer({nx:.4},{ny:.4},true)");
                let _ = proxy.send_event(UserEvent::KeyBuddyCommand { script });
            }
            Op::AiAnswer { result } => {
                let mut guard = core.lock().unwrap();
                guard.generating = false;
                match result.and_then(|text| Appearance::from_model(&text)) {
                    Ok(appearance) => {
                        guard.draft = Some(appearance);
                        guard.preview = Some("draft".into());
                        push_style(&guard, &proxy);
                    }
                    Err(message) => {
                        guard.photo = None;
                        let _ = proxy.send_event(UserEvent::KeyBuddyNotice { message });
                    }
                }
                push_settings_changed(&proxy);
            }
        }
    }
}

/// Primary-screen normalized pointer (Mac frame() parity: -1..1 both axes,
/// y grows upward).
fn normalize(x: i32, y: i32) -> (f64, f64) {
    let Some(area) = crate::win::primary_work_area() else {
        return (0.0, 0.0);
    };
    let width = (area.right - area.left).max(1) as f64;
    let height = (area.bottom - area.top).max(1) as f64;
    let nx = 2.0 * (x as f64 - (area.left + area.right) as f64 / 2.0) / width;
    let ny = 2.0 * ((area.top + area.bottom) as f64 / 2.0 - y as f64) / height;
    (nx.clamp(-1.0, 1.0), ny.clamp(-1.0, 1.0))
}

fn reply(proxy: &EventLoopProxy<UserEvent>, id: i64, ok: bool, payload: Option<String>, error: Option<String>) {
    let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
}

fn push_settings_changed(proxy: &EventLoopProxy<UserEvent>) {
    let _ = proxy.send_event(UserEvent::KeyBuddyChanged);
}

/// Pushes the current style + demo flag into the window (UI thread evals it).
fn push_style(core: &BuddyCore, proxy: &EventLoopProxy<UserEvent>) {
    let style = active_style(core);
    let json = style.to_value().to_string();
    let demo = !core.settings.enabled && core.preview.is_some();
    let script = format!("window.__keyBuddy && (window.__keyBuddy.style({json}), window.__keyBuddy.demo({demo}))");
    let _ = proxy.send_event(UserEvent::KeyBuddyCommand { script });
}

fn active_style(core: &BuddyCore) -> Appearance {
    let id = core.preview.as_deref().unwrap_or(core.saved.active.as_str());
    Appearance::preset(id, core.saved.custom.as_ref()).unwrap_or_else(Appearance::black)
}

/// Whether the cat window should be visible right now (Mac reconcile parity).
fn visible(core: &BuddyCore) -> bool {
    core.added && ((core.settings.enabled && !core.settings.hidden) || core.preview.is_some())
}

// ---------------------------------------------------------------------------
// Storage

fn load(root: &Path) -> (Settings, Saved) {
    let mut settings = Settings { enabled: false, position: "bottomRight".into(), size: "medium".into(), hidden: false };
    let mut saved = Saved { active: "black".into(), custom: None };
    if let Ok(text) = std::fs::read_to_string(root.join("settings.json")) {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            settings.enabled = value.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let position = value.get("position").and_then(Value::as_str).unwrap_or("");
            if window::valid_position(position) {
                settings.position = position.into();
            }
            let size = value.get("size").and_then(Value::as_str).unwrap_or("");
            if window::width_for(size) != 335.0 || size == "medium" {
                settings.size = if window::WIDTHS.iter().any(|(id, _)| *id == size) { size.into() } else { "medium".into() };
            }
            settings.hidden = value.get("hidden").and_then(Value::as_bool).unwrap_or(false);
        }
    }
    if let Ok(text) = std::fs::read_to_string(root.join("cats.json")) {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            if let Some(active) = value.get("active").and_then(Value::as_str) {
                saved.active = active.into();
            }
            saved.custom = value.get("custom").and_then(|custom| serde_json::from_value::<Appearance>(custom.clone()).ok());
        }
    }
    (settings, saved)
}

fn save(core: &BuddyCore) {
    let settings = json!({
        "version": 1,
        "enabled": core.settings.enabled,
        "position": core.settings.position,
        "size": core.settings.size,
        "hidden": core.settings.hidden,
    });
    let cats = json!({
        "version": 1,
        "active": core.saved.active,
        "custom": core.saved.custom.as_ref().map(|custom| custom.to_value()),
    });
    let _ = write_atomic(&core.root.join("settings.json"), serde_json::to_vec_pretty(&settings).unwrap_or_default());
    let _ = write_atomic(&core.root.join("cats.json"), serde_json::to_vec_pretty(&cats).unwrap_or_default());
}

fn write_atomic(target: &Path, data: Vec<u8>) -> Result<(), String> {
    let temp = target.with_extension("tmp");
    std::fs::write(&temp, &data).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, target).map_err(|e| e.to_string())
}

/// Whether the key-buddy sidebar feature is enabled (Mac setAdded parity).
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
        .map(|list| list.iter().any(|entry| entry.as_str() == Some("key-buddy")))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Gallery

fn cancel(core: &mut BuddyCore, clear_photo: bool) {
    core.preview = None;
    core.draft = None;
    if clear_photo {
        core.photo = None;
    }
}

fn choose_photo(core: &mut BuddyCore, proxy: &EventLoopProxy<UserEvent>) {
    let selection = crate::pocket::open_file_dialog(false, "PNG 图片\0*.png\0JPEG 图片\0*.jpg;*.jpeg\0所有文件\0*.*\0");
    let Some(paths) = selection else { return };
    let Some(path) = paths.into_iter().next() else { return };
    let Ok(data) = std::fs::read(&path) else {
        core.photo = None;
        return;
    };
    // Downscale for the model (768 px) and the settings-page thumbnail
    // (128 px), mirroring BuddyPhoto.read.
    let png = crate::pocket::downscale_png(&data, 768).unwrap_or(data.clone());
    let thumbnail = crate::pocket::downscale_png(&data, 128)
        .map(|small| format!("data:image/png;base64,{}", base64_encode(&small)))
        .unwrap_or_default();
    core.photo = Some(BuddyPhoto { png, thumbnail });
    core.draft = None;
    core.preview = None;
    push_settings_changed(proxy);
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        result.push(TABLE[(n >> 18) as usize & 63] as char);
        result.push(TABLE[(n >> 12) as usize & 63] as char);
        result.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        result.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    result
}

fn generate(core: &mut BuddyCore, proxy: &EventLoopProxy<UserEvent>, sender: &Sender<Op>) {
    if core.generating {
        return;
    }
    let Some(photo) = core.photo.as_ref() else {
        let _ = proxy.send_event(UserEvent::KeyBuddyNotice { message: zh_en("先选择一张照片。", "Choose a photo first.") });
        return;
    };
    let Some((base, token)) = core.server.clone() else {
        let _ = proxy.send_event(UserEvent::KeyBuddyNotice { message: zh_en("服务尚未就绪，请稍后重试。", "The service is not ready yet.") });
        return;
    };
    core.generating = true;
    push_settings_changed(proxy);
    let body = json!({
        "op": "stream",
        "action": "ask",
        "question": format!("{}\n{}", appearance::PROMPT_SYSTEM, appearance::PROMPT_USER),
        "text": "",
        "image": { "base64": base64_encode(&photo.png) },
        "language": "zh-CN",
        "history": [],
    });
    let sender = sender.clone();
    std::thread::Builder::new()
        .name("keybuddy-generate".into())
        .spawn(move || {
            let result = crate::shelf::stream_collect_pub(&base, &token, &body);
            let _ = sender.send(Op::AiAnswer { result });
        })
        .expect("key buddy generate thread");
}

// ---------------------------------------------------------------------------
// IPC

fn handle_ipc(core: &mut BuddyCore, id: i64, op: &str, values: &Value, proxy: &EventLoopProxy<UserEvent>, sender: &Sender<Op>) {
    match op {
        "catalog" => reply(proxy, id, true, Some(json_with_portraits(core).to_string()), None),
        "status" => reply(proxy, id, true, Some(status(core).to_string()), None),
        "enable" => {
            let yes = values.get("value").and_then(Value::as_bool).unwrap_or(false);
            cancel(core, true);
            core.settings.enabled = yes;
            core.settings.hidden = false;
            save(core);
            reconcile(core, proxy);
            reply(proxy, id, true, Some(status(core).to_string()), None);
            push_settings_changed(proxy);
        }
        "position" => {
            let Some(position) = values.get("value").and_then(Value::as_str) else {
                reply(proxy, id, false, None, Some(zh_en("位置不受支持。", "Unsupported position.")));
                return;
            };
            if !window::valid_position(position) {
                reply(proxy, id, false, None, Some(zh_en("位置不受支持。", "Unsupported position.")));
                return;
            }
            core.settings.position = position.into();
            save(core);
            reconcile(core, proxy);
            reply(proxy, id, true, Some(status(core).to_string()), None);
        }
        "size" => {
            let Some(size) = values.get("value").and_then(Value::as_str) else {
                reply(proxy, id, false, None, Some(zh_en("大小不受支持。", "Unsupported size.")));
                return;
            };
            if !window::WIDTHS.iter().any(|(name, _)| *name == size) {
                reply(proxy, id, false, None, Some(zh_en("大小不受支持。", "Unsupported size.")));
                return;
            }
            core.settings.size = size.into();
            save(core);
            reconcile(core, proxy);
            reply(proxy, id, true, Some(status(core).to_string()), None);
        }
        "visibility" => {
            if core.settings.enabled {
                cancel(core, true);
                core.settings.hidden = !core.settings.hidden;
                save(core);
                reconcile(core, proxy);
            }
            reply(proxy, id, true, Some(status(core).to_string()), None);
            push_settings_changed(proxy);
        }
        "permission" => {
            // Windows has no input-monitoring permission prompt; the hook is
            // always available once the feature is on.
            reply(proxy, id, true, Some(status(core).to_string()), None);
        }
        "preview" => {
            let Some(target) = values.get("value").and_then(Value::as_str) else {
                reply(proxy, id, false, None, Some(zh_en("没有这只猫。", "No such cat.")));
                return;
            };
            let known = Appearance::preset(target, core.saved.custom.as_ref()).is_some()
                || (target == "draft" && core.draft.is_some());
            if !known {
                reply(proxy, id, false, None, Some(zh_en("暂存台不可用。", "Shelf unavailable.")));
                return;
            }
            if target != "draft" {
                cancel(core, true);
            }
            core.preview = Some(target.into());
            reconcile(core, proxy);
            reply(proxy, id, true, Some(status(core).to_string()), None);
            push_settings_changed(proxy);
        }
        "apply" => {
            let Some(target) = core.preview.clone() else {
                reply(proxy, id, false, None, Some(zh_en("没有可应用的预览。", "Nothing to apply.")));
                return;
            };
            if target == "draft" {
                let Some(draft) = core.draft.clone() else {
                    reply(proxy, id, false, None, Some(zh_en("没有可应用的预览。", "Nothing to apply.")));
                    return;
                };
                core.saved.custom = Some(draft);
                core.saved.active = "custom".into();
            } else {
                core.saved.active = target;
            }
            cancel(core, true);
            save(core);
            reconcile(core, proxy);
            reply(proxy, id, true, Some(status(core).to_string()), None);
            push_settings_changed(proxy);
        }
        "dismiss" => {
            cancel(core, true);
            reconcile(core, proxy);
            reply(proxy, id, true, Some(status(core).to_string()), None);
            push_settings_changed(proxy);
        }
        "choosePhoto" => {
            choose_photo(core, proxy);
            reply(proxy, id, true, Some(status(core).to_string()), None);
        }
        "generate" => {
            generate(core, proxy, sender);
            reply(proxy, id, true, Some(status(core).to_string()), None);
        }
        "serverReady" => {
            let base = values.get("base").and_then(Value::as_str).unwrap_or_default().to_string();
            let token = values.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
            core.server = Some((base, token));
        }
        _ => reply(proxy, id, false, None, Some(zh_en("未知的键盘搭子操作。", "Unknown Key Buddy operation."))),
    }
}

/// Shows/hides the desktop window and pushes the style (Mac reconcile parity).
fn reconcile(core: &BuddyCore, proxy: &EventLoopProxy<UserEvent>) {
    let show = visible(core);
    let _ = proxy.send_event(UserEvent::KeyBuddyPanel {
        show,
        position: core.settings.position.clone(),
        size: core.settings.size.clone(),
    });
    push_style(core, proxy);
    push_settings_changed(proxy);
}

fn status(core: &BuddyCore) -> Value {
    json!({
        "enabled": core.settings.enabled,
        "visible": visible(core),
        "permission": true,
        "listening": core.settings.enabled,
        "size": core.settings.size,
        "position": core.settings.position,
        "cat": core.saved.active,
        "preview": core.preview,
        "hasCustom": core.saved.custom.is_some(),
        "hasDraft": core.draft.is_some(),
        "photo": core.photo.as_ref().map(|photo| photo.thumbnail.clone()),
        "generating": core.generating,
        "model": Value::Null,
        "service": Value::Null,
        "modelScope": "default",
        "imageConfirmed": true,
    })
}

fn json_with_portraits(core: &BuddyCore) -> Value {
    // Portrait thumbnails are not rendered on Windows (the settings page
    // falls back to text cards; noted in the release notes).
    let mut value = status(core);
    if let Some(object) = value.as_object_mut() {
        object.insert("portraits".into(), Value::Null);
    }
    value
}

// ---------------------------------------------------------------------------
// QA entry (AIR_STUDIO_KEYBUDDY_QA=1): appearance parsing + storage round trip.

pub fn run_storage_qa(data_dir: &Path) -> i32 {
    let root = data_dir.join("key-buddy-qa");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::create_dir_all(&root);
    let mut lines: Vec<String> = Vec::new();
    let mut code = 0;
    let mut core = BuddyCore {
        root: root.clone(),
        settings: Settings { enabled: false, position: "bottomRight".into(), size: "medium".into(), hidden: false },
        saved: Saved { active: "black".into(), custom: None },
        draft: None,
        preview: None,
        photo: None,
        generating: false,
        added: true,
        server: None,
    };
    core.settings.size = "large".into();
    core.settings.position = "topLeft".into();
    core.saved.custom = Some(Appearance::tabby());
    save(&core);
    let (settings, saved) = load(&root);
    if settings.size != "large" || settings.position != "topLeft" {
        lines.push("settings round trip: FAILED".into());
        code = 1;
    } else {
        lines.push("settings round trip: ok".into());
    }
    match &saved.custom {
        Some(custom) if custom.pattern == appearance::Pattern::Tabby => lines.push("custom cat round trip: ok".into()),
        _ => {
            lines.push("custom cat round trip: FAILED".into());
            code = 1;
        }
    }
    match Appearance::from_model("```json\n{\"pattern\":\"tuxedo\",\"coat\":\"charcoal\"}\n```") {
        Ok(appearance) if appearance.marking == appearance::Coat::Ivory => lines.push("model parsing: ok".into()),
        _ => {
            lines.push("model parsing: FAILED".into());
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
        let root = std::env::temp_dir().join(format!("keybuddy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn fresh(name: &str) -> BuddyCore {
        let root = scratch(name);
        BuddyCore {
            root,
            settings: Settings { enabled: false, position: "bottomRight".into(), size: "medium".into(), hidden: false },
            saved: Saved { active: "black".into(), custom: None },
            draft: None,
            preview: None,
            photo: None,
            generating: false,
            added: true,
            server: None,
        }
    }

    #[test]
    fn storage_round_trips_settings_and_custom_cat() {
        let mut core = fresh("storage");
        core.settings.size = "large".into();
        core.settings.position = "topLeft".into();
        core.saved.custom = Some(Appearance::siamese());
        save(&core);
        let (settings, saved) = load(&core.root);
        assert_eq!(settings.size, "large");
        assert_eq!(settings.position, "topLeft");
        assert_eq!(saved.custom.unwrap().pattern, appearance::Pattern::Point);
    }

    #[test]
    fn invalid_saved_values_fall_back_to_defaults() {
        let root = scratch("fallback");
        std::fs::write(
            root.join("settings.json"),
            serde_json::to_vec(&json!({"enabled": true, "position": "middle", "size": "huge"})).unwrap(),
        )
        .unwrap();
        let (settings, _) = load(&root);
        assert_eq!(settings.position, "bottomRight");
        assert_eq!(settings.size, "medium");
        assert!(settings.enabled);
    }

    #[test]
    fn status_matches_the_settings_page_contract() {
        let mut core = fresh("status");
        core.saved.custom = Some(Appearance::tabby());
        let state = status(&core);
        assert_eq!(state.get("permission"), Some(&json!(true)));
        assert_eq!(state.get("cat"), Some(&json!("black")));
        assert_eq!(state.get("hasCustom"), Some(&json!(true)));
        assert_eq!(state.get("modelScope"), Some(&json!("default")));
        assert_eq!(state.get("imageConfirmed"), Some(&json!(true)));
        let catalog = json_with_portraits(&core);
        assert!(catalog.get("portraits").is_some());
    }

    #[test]
    fn preview_and_apply_cycle_the_gallery() {
        let mut core = fresh("gallery");
        core.draft = Some(Appearance::calico());
        core.preview = Some("draft".into());
        // Applying the draft stores the custom cat and clears the draft.
        if core.preview.as_deref() == Some("draft") {
            core.saved.custom = core.draft.clone();
            core.saved.active = "custom".into();
            cancel(&mut core, true);
        }
        assert_eq!(core.saved.active, "custom");
        assert!(core.saved.custom.is_some());
        assert!(core.draft.is_none() && core.preview.is_none() && core.photo.is_none());
        assert_eq!(active_style(&core).pattern, appearance::Pattern::Calico);
    }
}
