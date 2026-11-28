// NuPhyLab Windows shell (port of native/AppHost.swift): tao window + wry
// WebView2, tray icon, node worker orchestration and the graceful quit chain
// (stdin EOF -> server restore chain -> 45s watchdog dialog).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod assist;
mod autostart;
mod capture;
mod colorpicker;
mod dragconvert;
mod hotkey;
mod https;
mod keybuddy;
mod mycommands;
mod pocket;
mod power;
mod replay;
mod selection;
mod shelf;
mod theme;
mod traymenu;
mod updater;
mod voicecontrol;
mod voiceinput;
mod webview;
mod win;
mod worker;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopProxy};
use tao::window::{Icon, Window, WindowBuilder};
use traymenu::{Tray, TrayAction};
use wry::WebView;

use worker::{WorkerLog, WorkerSlot};

#[derive(Debug)]
pub enum UserEvent {
    Ready { url: String },
    WorkerExited { code: Option<i32> },
    /// typingSounds bridge reply after the /api/typing round trip on the
    /// worker thread; payload/error are pre-serialized JSON fragments.
    BridgeReply { id: i64, ok: bool, payload: Option<String>, error: Option<String> },
    LanguageChanged { english: bool },
    PowerChanged { sleeping: bool },
    OsThemeChanged { dark: bool, accent: String },
    Tray(traymenu::TrayAction),
    QuitStillRestoring,
    FunctionKey { mac: u8, down: bool },
    QaProbe,
    QaAutoQuit,
    /// Keyboard Pocket panel visibility flips (worker thread → UI thread).
    PocketPanel { show: bool },
    /// Pocket recording watchdog: forwarded to the pocket worker for matching.
    PocketRecordTimeout { session: String },
    /// Smart Selection windows and streaming updates (worker thread → UI).
    SelectionOverlay { show: bool },
    SelectionShortcutReleased,
    SelectionPanel { show: bool, x: i32, y: i32, generation: u64, action: String },
    SelectionThumbnail { png: Vec<u8> },
    SelectionDelta { generation: u64, text: String },
    SelectionDone { generation: u64, ok: bool, text: String },
    SelectionRecordTimeout { session: String },
    /// Updater state changed (worker thread → UI thread): pushes the fresh
    /// status snapshot into the page as a `nuphylab:app-update` event.
    UpdateChanged,
    /// Voice Input state changed (worker thread → UI thread): pushes the
    /// fresh snapshot into the page as a `nuphylab:voice-input-state` event.
    VoiceStateChanged,
    /// Screen Awareness windows and streaming updates (worker thread → UI):
    /// the native Q&A panel, the region overlay and the stream lifecycle.
    AssistPanel { show: bool, x: i32, y: i32 },
    AssistOverlay { show: bool },
    AssistThumbnail { png: Vec<u8> },
    AssistContext { scope: String, note: String },
    AssistNote { status: String, note: String },
    AssistResume { scope: String },
    AssistWindowList { windows: Vec<String> },
    AssistBegin { generation: u64 },
    AssistDelta { generation: u64, text: String },
    AssistDone { generation: u64, ok: bool, text: String },
    /// The installer is verified and staged: run the graceful-quit chain and
    /// hand over to Inno Setup after the worker exits.
    UpdateInstallReady { setup: String },
    /// Color Picker windows and state pushes (worker thread → UI): the loupe
    /// overlay, the copied-color notice and page state refreshes.
    ColorPickerOverlay { show: bool },
    ColorPickerNotice { show: bool, hex: String, english: bool },
    ColorPickerChanged,
    ColorPickerRecordTimeout { session: String },
    /// Voice Control pushes (worker thread → UI): the two-press shortcut id
    /// and page state refreshes.
    VoiceControlShortcut { id: String },
    VoiceControlChanged,
    VoiceControlRecordTimeout { session: String },
    /// Instant Replay pushes (worker thread → UI): phase/last-file changes.
    ReplayChanged,
    ReplayRecordTimeout { session: String },
    /// Desktop Shelf pushes (worker thread → UI): the floating panel and
    /// settings-page refresh notifications.
    ShelfPanel { show: bool },
    ShelfPanelRefresh,
    ShelfSettingsChanged,
    /// Key Buddy pushes (worker thread → UI): the transparent window,
    /// evaluate_script commands, notices and settings refreshes.
    KeyBuddyPanel { show: bool, position: String, size: String },
    KeyBuddyCommand { script: String },
    KeyBuddyNotice { message: String },
    KeyBuddyChanged,
}

#[derive(Default)]
pub struct ShellState {
    pub terminating: bool,
    pub english: bool,
    pub base_url: Option<String>,
    pub token: String,
    pub poll_generation: u64,
}


#[derive(Clone, Serialize, Deserialize)]
struct WindowBounds {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

fn resolve_root() -> PathBuf {
    // Development override; the packaged layout resolves next to the exe.
    if let Some(root) = std::env::var_os("AIR_STUDIO_SHELL_ROOT") {
        return PathBuf::from(root);
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_data_dir() -> PathBuf {
    // The packaged shell always owns this env var; honoring a preset value is
    // a development/QA affordance to run against an isolated data directory.
    if let Some(dir) = std::env::var_os("AIR_STUDIO_DATA") {
        return PathBuf::from(dir);
    }
    std::env::var_os("APPDATA")
        .map(|base| PathBuf::from(base).join("Air Studio"))
        .unwrap_or_else(|| PathBuf::from("."))
}

// Bundled voice-input assets (layout parity with assets/typing-sounds).
pub fn voice_default_cleanup_prompt_path() -> std::path::PathBuf {
    resolve_root().join("assets").join("voice-input").join("cleanup-prompt.txt")
}

pub fn voice_service_presets_path() -> std::path::PathBuf {
    resolve_root().join("assets").join("voice-input").join("service-presets.json")
}

fn read_language(data_dir: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(data_dir.join("library.json")) else { return false };
    let Ok(value) = serde_json::from_str::<Value>(&text) else { return false };
    value.get("settings").and_then(|s| s.get("language")).and_then(Value::as_str) == Some("en")
}

fn read_token(data_dir: &std::path::Path) -> String {
    let Ok(text) = std::fs::read_to_string(data_dir.join("runtime.json")) else { return String::new() };
    let Ok(value) = serde_json::from_str::<Value>(&text) else { return String::new() };
    value.get("token").and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn load_icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let bytes = include_bytes!("../../../ui/public/nuphy-studio.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer).ok()?;
    match frame.color_type {
        png::ColorType::Rgba => Some((buffer, frame.width, frame.height)),
        png::ColorType::Rgb => {
            let mut rgba = Vec::with_capacity(frame.width as usize * frame.height as usize * 4);
            for pixel in buffer.chunks_exact(3) {
                rgba.extend_from_slice(pixel);
                rgba.push(255);
            }
            Some((rgba, frame.width, frame.height))
        }
        _ => None,
    }
}

fn load_bounds(data_dir: &std::path::Path) -> Option<WindowBounds> {
    let text = std::fs::read_to_string(data_dir.join("window-state.json")).ok()?;
    let bounds: WindowBounds = serde_json::from_str(&text).ok()?;
    if bounds.width < 720 || bounds.height < 520 {
        return None;
    }
    // Drop off-screen state (monitor unplugged or layout changed).
    let (vx, vy, vw, vh) = win::virtual_screen();
    if vw <= 0 || vh <= 0 {
        return None;
    }
    let visible = bounds.x >= vx - 64
        && bounds.y >= vy - 64
        && bounds.x < vx + vw
        && bounds.y < vy + vh
        && bounds.x + bounds.width as i32 > vx
        && bounds.y + bounds.height as i32 > vy;
    visible.then_some(bounds)
}

fn save_bounds(window: &Window, last_normal: Option<WindowBounds>, data_dir: &std::path::Path) {
    let Some(mut bounds) = last_normal else { return };
    bounds.maximized = window.is_maximized();
    let _ = std::fs::write(data_dir.join("window-state.json"), serde_json::to_vec(&bounds).unwrap_or_default());
}

fn default_window_placement(scale: f64) -> (LogicalSize<f64>, PhysicalPosition<i32>) {
    let area = win::primary_work_area();
    let Some(area) = area else {
        return (LogicalSize::new(1000.0, 660.0), PhysicalPosition::new(120, 90));
    };
    let visible_w = (area.right - area.left) as f64 / scale;
    let visible_h = (area.bottom - area.top) as f64 / scale;
    let width = (visible_w * 0.85).clamp(720.0, 1100.0);
    let height = (visible_h * 0.82 - 28.0).clamp(520.0, 700.0);
    let x = area.left as f64 + ((area.right - area.left) as f64 - width * scale) / 2.0;
    let y = area.top as f64 + ((area.bottom - area.top) as f64 - height * scale) / 2.0;
    (LogicalSize::new(width, height), PhysicalPosition::new(x as i32, y as i32))
}

fn snapshot_target(state: &Arc<Mutex<ShellState>>) -> Option<(String, String)> {
    let guard = state.lock().unwrap();
    guard.base_url.clone().map(|base| (base, guard.token.clone()))
}

fn start_poll(state: Arc<Mutex<ShellState>>, hotkeys: hotkey::SharedHotkeys, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) {
    let generation = state.lock().unwrap().poll_generation;
    std::thread::spawn(move || loop {
        {
            let guard = state.lock().unwrap();
            if guard.terminating || guard.poll_generation != generation || guard.base_url.is_none() {
                break;
            }
        }
        // One request at a time, mirroring hotkeyStateTask: the 3s timeout
        // can exceed the 500ms cadence without piling up queries.
        let Some((base, token)) = snapshot_target(&state) else { break };
        if let Some(value) = https::get_state(&base, &token, Duration::from_secs(3)) {
            let english = value.get("settings").and_then(|s| s.get("language")).and_then(Value::as_str) == Some("en");
            let changed = {
                let mut guard = state.lock().unwrap();
                if guard.terminating || guard.poll_generation != generation {
                    break;
                }
                if guard.english != english {
                    guard.english = english;
                    true
                } else {
                    false
                }
            };
            if changed {
                let _ = proxy.send_event(UserEvent::LanguageChanged { english });
            }
            // AudioCapture.sync parity: desired capture state comes from the
            // same poll; a failed / missed answer must NOT be read as
            // "disabled" (BUG_AUDIT P2-2) — sync only runs on real answers.
            // The screen-ambient source routes to the DXGI capture module.
            let capture_desired = value.get("audio").and_then(|a| a.get("capture"));
            if capture_desired.and_then(|c| c.get("source")).and_then(Value::as_str) == Some("screen") {
                audio::sync(None, &base, &token, &log);
                capture::sync(capture_desired, &base, &token, &log);
            } else {
                capture::stop_active();
                audio::sync(capture_desired, &base, &token, &log);
            }
        }
        // codexKeyStatus refresh (throttled internally) plus held-slot flush
        // after a gate flip.
        hotkey::refresh_tick(&hotkeys, &base, &token);
        std::thread::sleep(Duration::from_millis(500));
    });
    // Server gone or polling superseded: stop capture (watchdog parity).
    audio::stop_active();
}

fn begin_terminate(
    state: &Arc<Mutex<ShellState>>,
    hotkeys: &hotkey::SharedHotkeys,
    hotkey_engine: &mut hotkey::HotkeyEngine,
    pocket_hook: &mut pocket::PocketHook,
    drag_hook: &mut dragconvert::trigger::DragHook,
    selection_hook: &mut selection::hook::SelectionHook,
    voice_hook: &mut voiceinput::hotkeys::VoiceHook,
    picker_hook: &mut colorpicker::hotkeys::PickerHook,
    voicecontrol_hook: &mut voicecontrol::hotkeys::VoiceControlHook,
    replay_hook: &mut replay::hotkeys::ReplayHook,
    shelf_hook: &mut shelf::hotkeys::ShelfHook,
    buddy_hook: &mut keybuddy::hotkeys::BuddyHook,
    worker_slot: &WorkerSlot,
    worker_exited: &Arc<AtomicBool>,
    webview_slot: &Rc<RefCell<Option<WebView>>>,
    log: &Arc<WorkerLog>,
    proxy: &EventLoopProxy<UserEvent>,
) {
    {
        let mut guard = state.lock().unwrap();
        if guard.terminating {
            return;
        }
        guard.terminating = true;
        guard.poll_generation += 1;
    }
    hotkeys.lock().unwrap().terminating = true;
    // stopHotkeyMonitoring parity: audio and screen capture stop and held
    // slots release before the server starts its restore chain; the queue
    // drains buffered sends before closing.
    audio::stop_active();
    capture::stop_active();
    hotkey_engine.stop();
    pocket_hook.stop();
    drag_hook.stop();
    selection_hook.stop();
    voice_hook.stop();
    picker_hook.stop();
    voicecontrol_hook.stop();
    replay_hook.stop();
    shelf_hook.stop();
    buddy_hook.stop();
    if let Some(webview) = webview_slot.borrow().as_ref() {
        let _ = webview.evaluate_script(
            "window.__AIR_EXITING__ = true; window.dispatchEvent(new Event('nuphylab:shutdown'));",
        );
    }
    let mut slot = worker_slot.lock().unwrap();
    if let Some(worker) = slot.as_mut() {
        if !worker.request_graceful_exit() {
            log.append(b"Worker shutdown signal failed: stdin already closed; force terminating\n");
            worker.kill();
        }
        // stdin closed: node runs its restore chain and exits on its own.
    }
    drop(slot);
    let proxy = proxy.clone();
    let exited = worker_exited.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(45));
        if !exited.load(Ordering::SeqCst) {
            let _ = proxy.send_event(UserEvent::QuitStillRestoring);
        }
    });
}

/// Port of workerDidExit: backup-aware message boxes. Blocking (runs its own
/// message pump), like the macOS modal alerts.
fn show_worker_exit_dialog(data_dir: &std::path::Path, log_path: &std::path::Path, english: bool, failed: bool) {
    let t = |zh: &'static str, en: &'static str| -> &'static str { if english { en } else { zh } };
    let has_backup = [
        "original-lighting.json",
        "original-lighting.profile-0.json",
        "original-lighting.profile-1.json",
    ]
    .iter()
    .any(|name| data_dir.join(name).exists());
    let has_key_backup = ["key-mapping-backup.json", "function-key-backup.json"]
        .iter()
        .any(|name| data_dir.join(name).exists());
    let title = if failed {
        if has_backup {
            t("未能确认键盘恢复", "Keyboard Restore Unconfirmed")
        } else if has_key_backup {
            t("未能确认功能键恢复", "Function Key Restore Unconfirmed")
        } else {
            t("退出检查未完成", "Quit Checks Incomplete")
        }
    } else {
        t("灯光服务已停止", "Lighting Service Stopped")
    };
    let backup_message = if has_backup {
        t(
            "原始灯效备份仍保留在本机。连接键盘后重新打开 NuPhyLab，可再次尝试恢复。",
            "The original lighting backup is preserved on this computer. Connect the keyboard and reopen NuPhyLab to retry restoration.",
        )
    } else if has_key_backup {
        t(
            "部分功能键尚未确认恢复，按键适配备份已保留。重新打开 NuPhyLab 后会再次尝试恢复。",
            "Some function keys could not be verified as restored. The key mapping backup is preserved. Reopen NuPhyLab to retry.",
        )
    } else {
        t(
            "服务已经停止，但退出检查未全部通过。详细原因已记录在日志中。",
            "The service stopped, but some quit checks did not pass. Details have been saved in the log.",
        )
    };
    let log_exists = log_path.exists();
    let mut text = backup_message.to_string();
    if log_exists {
        text.push_str(&format!("\n{}\n{}", t("诊断日志已保存在：", "Diagnostic logs saved at:"), log_path.display()));
    } else {
        text.push_str(t("\n诊断日志未能写入本机存储。", "\nUnable to save diagnostic logs on this computer."));
    }
    win::alert(&text, title, failed);
    if log_exists && win::ask_yes_no(t("打开日志所在文件夹？", "Open the log folder?"), "NuPhyLab") {
        win::show_in_explorer(&log_path.to_string_lossy());
    }
}

fn main() {
    let root = resolve_root();
    let data_dir = resolve_data_dir();
    // Keyboard Pocket storage QA: exercises the exact store paths in an
    // isolated directory and exits (QA / field-support affordance).
    if std::env::var("AIR_STUDIO_POCKET_QA").ok().as_deref() == Some("1") {
        let code = pocket::run_storage_qa(&data_dir);
        std::process::exit(code);
    }
    // Desktop Shelf storage/settings QA: store round trips plus the option
    // validation paths in an isolated directory (QA / field-support affordance).
    if std::env::var("AIR_STUDIO_SHELF_QA").ok().as_deref() == Some("1") {
        let code = shelf::run_storage_qa(&data_dir);
        std::process::exit(code);
    }
    // Key Buddy QA: appearance parsing plus settings/cat storage round trips
    // in an isolated directory (QA / field-support affordance).
    if std::env::var("AIR_STUDIO_KEYBUDDY_QA").ok().as_deref() == Some("1") {
        let code = keybuddy::run_storage_qa(&data_dir);
        std::process::exit(code);
    }
    // Drag Convert conversion QA: real image/zip/tar/mergePDF round trips in
    // an isolated directory (QA / field-support affordance).
    if std::env::var("AIR_STUDIO_DRAG_QA").ok().as_deref() == Some("1") {
        let code = dragconvert::run_conversion_qa(&data_dir);
        std::process::exit(code);
    }
    // Smart Selection QA: pure logic paths (rect normalization, shortcut
    // conversion, tables, state machine, persistence) in an isolated
    // directory — no screen, no server, no API key required.
    if std::env::var("AIR_STUDIO_SELECTION_QA").ok().as_deref() == Some("1") {
        let code = selection::run_selection_qa(&data_dir);
        std::process::exit(code);
    }
    // In-app updater QA: check → download → verify against a local fixture
    // server plus the tamper/replay negative cases (scripts/qa-updater-win.mjs
    // drives it). The installer step is a dry run — nothing is really
    // installed.
    if std::env::var("AIR_STUDIO_UPDATE_QA").ok().as_deref() == Some("1") {
        let code = updater::run_update_qa(&data_dir);
        std::process::exit(code);
    }
    // Diagnostics entry point (QA / field support): duplicate the primary
    // display for a few seconds, write the zone grid next to the logs and exit.
    // Verifies the exact code path the screen-ambient source uses.
    if let Ok(seconds) = std::env::var("AIR_STUDIO_SCREEN_PROBE") {
        let seconds = seconds.parse::<f64>().unwrap_or(5.0);
        let report = match capture::probe_duplication(seconds) {
            Ok(summary) => capture::probe_report(&summary),
            Err(error) => format!("screen probe failed: {error}\n"),
        };
        let target = data_dir.join("screen-probe.txt");
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::write(&target, &report);
        print!("{report}");
        std::process::exit(if report.contains("screen probe failed") { 1 } else { 0 });
    }
    // Autostart self-check: enable, read back, then restore the previous state.
    // Exercises the exact registry path the tray toggle uses.
    if std::env::var("AIR_STUDIO_AUTOSTART_QA").ok().as_deref() == Some("1") {
        let exe = autostart::current_exe_path().unwrap_or_default();
        let before = autostart::enabled_for(&exe);
        let mut lines = format!("exe: {exe}\nbefore: {before}\n");
        let mut code = 0;
        match autostart::set(true, &exe) {
            Ok(()) => {
                let stored = autostart::read_run_value().unwrap_or_default();
                let enabled = autostart::enabled_for(&exe);
                lines.push_str(&format!("after enable: stored={stored} enabled={enabled}\n"));
                if !enabled || !stored.contains("NuPhyLab.exe") {
                    code = 1;
                }
            }
            Err(error) => {
                lines.push_str(&format!("enable failed: {error}\n"));
                code = 1;
            }
        }
        if let Err(error) = autostart::set(before, &exe) {
            lines.push_str(&format!("restore failed: {error}\n"));
            code = 1;
        }
        lines.push_str(&format!("restored: {}\n", autostart::enabled_for(&exe)));
        let target = data_dir.join("autostart-qa.txt");
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::write(&target, &lines);
        print!("{lines}");
        std::process::exit(code);
    }
    let log_path = data_dir.join("Logs").join("worker.log");
    let log = Arc::new(WorkerLog::new(log_path.clone()));
    let english = read_language(&data_dir);
    let state = Arc::new(Mutex::new(ShellState { english, ..Default::default() }));
    let hotkeys = hotkey::shared();
    let mut hotkey_engine = hotkey::HotkeyEngine::new(hotkeys.clone());

    let event_loop = tao::event_loop::EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let scale = event_loop.primary_monitor().map(|m| m.scale_factor()).unwrap_or(1.0);

    let (window_icon, tray_icon) = match load_icon_rgba() {
        Some((rgba, width, height)) => (
            Icon::from_rgba(rgba.clone(), width, height).ok(),
            tray_icon::Icon::from_rgba(rgba, width, height).ok(),
        ),
        None => (None, None),
    };
    let saved_bounds = load_bounds(&data_dir);
    let mut builder = WindowBuilder::new()
        .with_title("NuPhyLab")
        .with_resizable(true)
        .with_min_inner_size(LogicalSize::new(720.0, 520.0));
    builder = match window_icon {
        Some(icon) => builder.with_window_icon(Some(icon)),
        None => builder,
    };
    builder = match &saved_bounds {
        Some(bounds) => builder
            .with_position(PhysicalPosition::new(bounds.x, bounds.y))
            .with_inner_size(tao::dpi::PhysicalSize::new(bounds.width, bounds.height))
            .with_maximized(bounds.maximized),
        None => {
            let (size, position) = default_window_placement(scale);
            builder.with_inner_size(size).with_position(position)
        }
    };
    let window = builder.build(&event_loop).expect("window");

    // Keyboard Pocket: shared hook runtime + worker thread + native panel
    // window (hidden until a prefix hold or the openPanel op shows it).
    let pocket_shared = pocket::SharedPocket::new(std::sync::Mutex::new(pocket::PocketRuntime::new()));
    let (pocket_handle, pocket_core) = pocket::spawn(&data_dir, log.clone(), proxy.clone(), pocket_shared.clone());
    let mut pocket_hook = pocket::PocketHook::new(pocket_shared.clone());
    let pocket_panel = pocket::panel::Panel::create(&event_loop);

    // Drag Convert: wheel-menu window thread + worker + independent trigger
    // hook (never swallows keystrokes; the menu only opens during file drags).
    let (drag_handle, drag_core, drag_runtime) = dragconvert::spawn(&data_dir, log.clone(), proxy.clone(), english);
    let mut drag_hook = dragconvert::trigger::DragHook::new(drag_runtime.clone());

    // Smart Selection: shared hook runtime + worker thread + the overlay
    // (fullscreen region selector) and answer panel windows.
    let selection_shared = selection::hook::SharedSelection::new(std::sync::Mutex::new(selection::hook::SelectionRuntime::new()));
    let (selection_handle, selection_core) = selection::spawn(&data_dir, log.clone(), proxy.clone(), selection_shared.clone());
    let mut selection_hook = selection::hook::SelectionHook::new(selection_shared.clone());
    let mut selection_overlay = selection::overlay::Overlay::create(&event_loop);
    let mut selection_panel = selection::panel::Panel::create(&event_loop, selection_handle.sender());

    // In-app updater: bridge worker only; it never touches hooks or the server.
    let (updater_handle, updater_core) = updater::spawn(&data_dir, log.clone(), proxy.clone());

    // Voice Input: settings/credential worker; the capture pipeline wires into
    // this worker's session loop (S6 milestone: file transcription). The
    // conflict context feeds shortcut validation (selection + codex slots).
    let conflicts = Arc::new(voiceinput::ConflictContext {
        selection: selection_core.clone(),
        hotkeys: hotkeys.clone(),
    });
    let voice = voiceinput::spawn(&data_dir, log.clone(), proxy.clone(), conflicts.clone());
    let mut voice_hook = voiceinput::hotkeys::VoiceHook::new(voice.hook_runtime.clone());

    // 桌面临时暂存台: store/settings worker + shortcut hook + floating panel +
    // the screen-edge drop strip (Mac ShelfDragTrigger redesign).
    let shelf = shelf::spawn(&data_dir, log.clone(), proxy.clone(), conflicts.clone());
    let mut shelf_hook = shelf::hotkeys::ShelfHook::new(shelf.hook_runtime.clone());
    let mut shelf_panel = shelf::panel::Panel::create(&event_loop);

    // 键盘搭子: gallery worker + event tap + the transparent click-through
    // wry window (the SVG cat and its motion engine live in the page).
    let buddy = keybuddy::spawn(&data_dir, log.clone(), proxy.clone());
    let mut buddy_hook = keybuddy::hotkeys::BuddyHook::new(buddy.hook_runtime.clone());
    let buddy_window = keybuddy::window::BuddyWindow::create(&event_loop);

    // 取色器: shortcut hook + worker + the magnifier loupe and notice windows
    // (the loupe owns the resident DXGI grabber on the UI thread).
    let picker = colorpicker::spawn(&data_dir, log.clone(), proxy.clone(), conflicts);
    let mut picker_hook = colorpicker::hotkeys::PickerHook::new(picker.hook_runtime.clone());
    let mut picker_loupe = colorpicker::loupe::Loupe::create(&event_loop, picker.handle.sender());
    let mut picker_notice = colorpicker::loupe::Notice::create(&event_loop);

    // 语音控制: command shortcut hook + worker (transcription rides the
    // voice-input channel; understanding goes through the model server-side).
    let voicecontrol = voicecontrol::spawn(&data_dir, log.clone(), proxy.clone(), voice.hook_runtime.clone());
    let mut voicecontrol_hook = voicecontrol::hotkeys::VoiceControlHook::new(voicecontrol.hook_runtime.clone());

    // 即时回放: resident DXGI grabber + JPEG ring + worker (MF encodes on
    // save); the save shortcut hook arms only while recording.
    let (replay_handle, replay_hook_runtime) = replay::spawn(&data_dir, log.clone(), proxy.clone());
    let mut replay_hook = replay::hotkeys::ReplayHook::new(replay_hook_runtime);

    // 我的指令: server-backed library bridge (no hooks; the smart selection
    // panel is the Windows trigger).
    let mycommands_handle = mycommands::spawn(log.clone(), proxy.clone());

    // 智能辅助 (clipboard history recorder + settings bridge + screen
    // awareness). The poller records while enabled; the native Q&A panel and
    // the region overlay answer the screen-awareness feature.
    let assist_handle = assist::spawn(&data_dir, log.clone(), proxy.clone());
    let mut assist_overlay = selection::overlay::Overlay::create(&event_loop);
    let mut assist_panel = assist::panel::Panel::create(&event_loop, assist_handle.sender());

    let mut tray = match tray_icon {
        Some(icon) => {
            let exe = autostart::current_exe_path().unwrap_or_default();
            let enabled = !exe.is_empty() && autostart::enabled_for(&exe);
            if !exe.is_empty() {
                // A moved install (portable zip) leaves a stale Run entry;
                // self-heal so the toggle always reflects this location.
                if enabled {
                    let _ = autostart::set(true, &exe);
                }
            }
            Tray::build(icon, english, enabled, proxy.clone())
        }
        None => {
            log.append(b"Tray icon asset missing; tray unavailable\n");
            // A shell without a tray cannot be quit gracefully; refuse to run half-alive.
            win::alert("图标资源缺失，无法启动托盘。", "NuPhyLab", true);
            std::process::exit(1);
        }
    };

    let worker_slot: WorkerSlot = Arc::new(Mutex::new(None));
    let worker_exited = Arc::new(AtomicBool::new(false));
    match worker::spawn(&root, &data_dir, log.clone(), proxy.clone()) {
        Ok(worker) => *worker_slot.lock().unwrap() = Some(worker),
        Err(error) => {
            let t = |zh: &'static str, en: &'static str| -> &'static str { if english { en } else { zh } };
            win::alert(&error, t("无法启动 NuPhyLab", "Unable to Start NuPhyLab"), true);
            std::process::exit(1);
        }
    }

    // Sleep/resume notifications and OS theme watching outlive the worker.
    power::watch(proxy.clone());
    theme::watch(proxy.clone());

    if std::env::var("AIR_STUDIO_SHELL_QA").ok().as_deref() == Some("1") {
        let probe_proxy = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(3000));
            let _ = probe_proxy.send_event(UserEvent::QaProbe);
        });
        let quit_proxy = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(8000));
            let _ = quit_proxy.send_event(UserEvent::QaAutoQuit);
        });
    }

    let webview_slot: Rc<RefCell<Option<WebView>>> = Rc::new(RefCell::new(None));
    let devtools = std::env::var("AIR_STUDIO_DEVTOOLS").ok().as_deref() == Some("1");
    // Verified installer waiting for the graceful-quit chain to finish before
    // it is launched outside the shell's job object.
    let mut pending_setup: Option<String> = None;

    let mut last_normal = saved_bounds.filter(|b| !b.maximized);
    let mut last_bounds_write = Instant::now();
    let mut pending_save = false;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::Ready { url }) => {
                {
                    let mut guard = state.lock().unwrap();
                    guard.token = read_token(&data_dir);
                    guard.base_url = Some(url.clone());
                }
                hotkey::start_slot_queue(&url, &state.lock().unwrap().token, log.clone());
                hotkey_engine.start(proxy.clone());
                pocket_hook.start(pocket_handle.sender());
                drag_hook.start(&drag_core);
                shelf_hook.start(shelf.handle.sender());
                shelf.handle.send(shelf::Op::Ipc {
                    id: 0,
                    op: "serverReady".into(),
                    values: serde_json::json!({ "base": url.clone(), "token": state.lock().unwrap().token.clone() }),
                });
                buddy_hook.start(buddy.handle.sender());
                buddy.handle.send(keybuddy::Op::Ipc {
                    id: 0,
                    op: "serverReady".into(),
                    values: serde_json::json!({ "base": url.clone(), "token": state.lock().unwrap().token.clone() }),
                });
                selection_handle.send(selection::Op::ServerReady { base: url.clone(), token: state.lock().unwrap().token.clone() });
                selection_hook.start(selection_handle.sender());
                voice_hook.start(voice.handle.sender());
                mycommands_handle.send(mycommands::Op::ServerReady { base: url.clone(), token: state.lock().unwrap().token.clone() });
                assist_handle.send(assist::Op::ServerReady { base: url.clone(), token: state.lock().unwrap().token.clone() });
                picker_hook.start(picker.handle.sender());
                voicecontrol.handle.send(voicecontrol::Op::ServerReady { base: url.clone(), token: state.lock().unwrap().token.clone() });
                voicecontrol_hook.start(voicecontrol.handle.sender());
                replay_hook.start(replay_handle.sender());
                match webview::build(&window, &url, hotkeys.clone(), state.clone(), proxy.clone(), log.clone(), webview_slot.clone(), pocket_handle.clone(), drag_handle.clone(), selection_handle.clone(), updater_handle.clone(), voice.handle.clone(), mycommands_handle.clone(), assist_handle.clone(), picker.handle.clone(), voicecontrol.handle.clone(), replay_handle.clone(), shelf.handle.clone(), buddy.handle.clone()) {
                    Ok(webview) => {
                        if devtools {
                            webview.open_devtools();
                        }
                        // The OS theme watcher sends on change only; apply the
                        // current theme once so the first paint is already right.
                        let current = theme::read();
                        let _ = webview.evaluate_script(&theme::apply_script(&current));
                        *webview_slot.borrow_mut() = Some(webview);
                        start_poll(state.clone(), hotkeys.clone(), log.clone(), proxy.clone());
                        // One silent update check, 10 minutes after launch
                        // (AIR_STUDIO_NO_UPDATE_CHECK=1 turns it off inside
                        // the updater worker).
                        let auto_handle = updater_handle.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(updater::AUTO_CHECK_DELAY);
                            auto_handle.send(updater::Op::AutoCheck);
                        });
                    }
                    Err(error) => {
                        log.append(format!("WebView build failed: {}\n", error).as_bytes());                        let t = |zh: &'static str, en: &'static str| -> &'static str { if english { en } else { zh } };
                        // Win10 machines without the Evergreen runtime fail here;
                        // Win11 ships it. Point the user at the installer.
                        let message = error.to_string();
                        let runtime_missing = ["webview2", "0x80070002", "cannot find the file"]
                            .iter()
                            .any(|needle| message.to_lowercase().contains(*needle));
                        if runtime_missing {
                            let prompt = t(
                                "未检测到 WebView2 运行时（Windows 10 需要单独安装，Windows 11 已内置）。\
是否打开官方下载页面？安装完成后重新运行 NuPhyLab。",
                                "The WebView2 Runtime was not found (Windows 10 needs a separate install; \
Windows 11 ships it). Open the official download page? After installing, run NuPhyLab again.",
                            );
                            let caption = t("缺少 WebView2 运行时", "WebView2 Runtime Missing");
                            if win::ask_yes_no(prompt, caption) {
                                win::shell_open("https://developer.microsoft.com/microsoft-edge/webview2/");
                            }
                        } else {
                            win::alert(&message, t("无法启动 NuPhyLab", "Unable to Start NuPhyLab"), true);
                        }
                        std::process::exit(1);
                    }
                }
            }
            Event::UserEvent(UserEvent::LanguageChanged { english }) => {
                tray.set_language(english);
                dragconvert::set_english(english);
            }
            Event::UserEvent(UserEvent::PocketPanel { show }) => {
                if show {
                    pocket_panel.show();
                    if let Ok(guard) = pocket_core.lock() {
                        pocket_panel.repaint(&guard);
                    }
                } else {
                    pocket_panel.hide();
                }
            }
            Event::UserEvent(UserEvent::PocketRecordTimeout { session }) => {
                pocket_handle.send(pocket::Op::RecordTimeout { session });
            }
            // Desktop Shelf: panel visibility, panel data pushes and the
            // settings-page refresh notification.
            Event::UserEvent(UserEvent::ShelfPanel { show }) => {
                if show {
                    if let Ok(guard) = shelf.core.lock() {
                        let (name, items, notice) = shelf::panel_items(&guard);
                        shelf_panel.update(name, items, notice);
                    }
                    shelf_panel.show();
                } else {
                    shelf_panel.hide();
                }
            }
            Event::UserEvent(UserEvent::ShelfPanelRefresh) => {
                if shelf_panel.visible() {
                    if let Ok(guard) = shelf.core.lock() {
                        let (name, items, notice) = shelf::panel_items(&guard);
                        shelf_panel.update(name, items, notice);
                    }
                }
            }
            Event::UserEvent(UserEvent::ShelfSettingsChanged) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let _ = webview.evaluate_script("window.dispatchEvent(new Event('nuphylab:shelf-settings'));");
                }
            }
            // Key Buddy: window visibility, motion-engine commands, notices.
            Event::UserEvent(UserEvent::KeyBuddyPanel { show, position, size }) => {
                if show {
                    buddy_window.show(&position, &size);
                } else {
                    buddy_window.hide();
                }
            }
            Event::UserEvent(UserEvent::KeyBuddyCommand { script }) => {
                buddy_window.eval(&script);
            }
            Event::UserEvent(UserEvent::KeyBuddyNotice { message }) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let script = format!(
                        "window.dispatchEvent(new CustomEvent('nuphylab:key-buddy-notice',{{detail:{{message:{}}}}}))",
                        serde_json::to_string(&message).unwrap_or_else(|_| "\"\"".into())
                    );
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::KeyBuddyChanged) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let _ = webview.evaluate_script("window.dispatchEvent(new Event('nuphylab:key-buddy'));");
                }
            }
            Event::UserEvent(UserEvent::SelectionOverlay { show }) => {
                if show {
                    selection_overlay.show();
                } else {
                    selection_overlay.hide();
                }
            }
            Event::UserEvent(UserEvent::SelectionShortcutReleased) => {
                // Released before dragging: cancel quietly (keep the overlay
                // when a drag is in progress).
                if selection_overlay.cancel_if_undragged() {
                    selection_handle.send(selection::Op::SelectionCancelled);
                }
            }
            Event::UserEvent(UserEvent::SelectionPanel { show, x, y, generation, action }) => {
                if show {
                    if selection_panel.generation() != generation {
                        selection_panel.begin_request(generation);
                    }
                    selection_panel.set_action(&action);
                    if x >= 0 && y >= 0 {
                        selection_panel.show_at(x, y);
                    } else {
                        // Keep the current position (action switch / follow-up).
                        selection_panel.window.set_visible(true);
                        selection_panel.window.request_redraw();
                    }
                } else {
                    selection_panel.hide();
                }
            }
            Event::UserEvent(UserEvent::SelectionThumbnail { png }) => {
                selection_panel.set_thumbnail_png(&png);
            }
            Event::UserEvent(UserEvent::SelectionDelta { generation, text }) => {
                selection_panel.append_delta(generation, &text);
            }
            Event::UserEvent(UserEvent::SelectionDone { generation, ok, text }) => {
                selection_panel.finish(generation, ok, &text);
            }
            Event::UserEvent(UserEvent::SelectionRecordTimeout { session }) => {
                selection_handle.send(selection::Op::RecordTimeout { session });
            }
            Event::UserEvent(UserEvent::BridgeReply { id, ok, payload, error }) => {
                // The WebView only runs on the event-loop thread; the async
                // /api/typing reply lands here from the worker thread.
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let script = webview::bridge_reply_script(id, ok, payload.as_deref(), error.as_deref());
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::UpdateChanged) => {
                // Push the fresh updater status into the page; the Settings →
                // About panel listens for `nuphylab:app-update` events.
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let status = updater::status_snapshot(&updater_core);
                    let script = format!(
                        "window.dispatchEvent(new CustomEvent('nuphylab:app-update',{{detail:{status}}}));"
                    );
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::VoiceStateChanged) => {
                // Push the fresh voice-input snapshot into the page; the panel
                // listens for `nuphylab:voice-input-state` events (level meter
                // and phase updates ride these, emit() parity).
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let status = voiceinput::state_snapshot(&voice.core);
                    let script = format!(
                        "window.dispatchEvent(new CustomEvent('nuphylab:voice-input-state',{{detail:{status}}}));"
                    );
                    let _ = webview.evaluate_script(&script);
                }
            }
            // Screen Awareness: worker → panel/overlay window mutations.
            Event::UserEvent(UserEvent::AssistPanel { show, x, y }) => {
                if show {
                    if x >= 0 && y >= 0 {
                        assist_panel.show_at(x, y);
                    } else {
                        assist_panel.show_here();
                    }
                } else {
                    assist_panel.hide();
                }
            }
            Event::UserEvent(UserEvent::AssistOverlay { show }) => {
                if show {
                    assist_overlay.show();
                } else {
                    assist_overlay.hide();
                }
            }
            Event::UserEvent(UserEvent::AssistThumbnail { png }) => {
                assist_panel.set_thumbnail_png(&png);
            }
            Event::UserEvent(UserEvent::AssistContext { scope, note }) => {
                assist_panel.set_context(&scope, &note);
                assist_panel.focus_edit();
            }
            Event::UserEvent(UserEvent::AssistNote { status, note }) => {
                assist_panel.set_status(&status, &note);
            }
            Event::UserEvent(UserEvent::AssistResume { scope }) => {
                assist_panel.show_interaction(&scope);
                assist_panel.show_here();
            }
            Event::UserEvent(UserEvent::AssistWindowList { windows }) => {
                assist_panel.set_windows(windows);
                assist_panel.show_here();
            }
            Event::UserEvent(UserEvent::AssistBegin { generation }) => {
                assist_panel.begin_request(generation);
            }
            Event::UserEvent(UserEvent::AssistDelta { generation, text }) => {
                assist_panel.append_delta(generation, &text);
            }
            Event::UserEvent(UserEvent::AssistDone { generation, ok, text }) => {
                assist_panel.finish(generation, ok, &text);
            }
            // Color Picker: worker → loupe/notice windows and page refreshes.
            Event::UserEvent(UserEvent::ColorPickerOverlay { show }) => {
                if show {
                    picker_loupe.show();
                } else {
                    picker_loupe.hide();
                }
            }
            Event::UserEvent(UserEvent::ColorPickerNotice { show, hex, english }) => {
                if show {
                    // "#RRGGBB" → swatch channels (the worker owns the state;
                    // parsing here keeps the notice window self-contained).
                    let channels: Vec<u8> = hex
                        .trim_start_matches('#')
                        .as_bytes()
                        .chunks(2)
                        .filter_map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap_or(""), 16).ok())
                        .collect();
                    let color = if channels.len() == 3 { (channels[0], channels[1], channels[2]) } else { (0, 0, 0) };
                    picker_notice.show(color, &hex, english);
                } else {
                    picker_notice.hide();
                }
            }
            Event::UserEvent(UserEvent::ColorPickerChanged) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let script = "window.dispatchEvent(new CustomEvent('nuphylab:color-picker'));".to_string();
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::ColorPickerRecordTimeout { session }) => {
                picker.handle.send(colorpicker::Op::RecordTimeout { session });
            }
            // Voice Control: the two-press shortcut id and page refreshes.
            Event::UserEvent(UserEvent::VoiceControlShortcut { id }) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let script = format!(
                        "window.dispatchEvent(new CustomEvent('nuphylab:voice-control-shortcut',{{detail:{}}}))",
                        serde_json::to_string(&id).unwrap_or_else(|_| "\"\"".into())
                    );
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::VoiceControlChanged) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let script = "window.dispatchEvent(new CustomEvent('nuphylab:voice-control'));".to_string();
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::VoiceControlRecordTimeout { session }) => {
                voicecontrol.handle.send(voicecontrol::Op::RecordTimeout { session });
            }
            // Instant Replay: page refreshes ride a CustomEvent; sleep clears
            // the buffer (willSleep parity).
            Event::UserEvent(UserEvent::ReplayChanged) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let script = "window.dispatchEvent(new CustomEvent('nuphylab:screen-replay'));".to_string();
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::ReplayRecordTimeout { session }) => {
                replay_handle.send(replay::Op::RecordTimeout { session });
            }
            Event::UserEvent(UserEvent::UpdateInstallReady { setup }) => {
                // Stage the installer, then run the graceful-quit chain: the
                // server restores the keyboard first, the worker exits, and
                // only then does the shell hand over to Inno Setup.
                pending_setup = Some(setup);
                log.append(format!("[updater] installer verified and staged; beginning graceful exit\n").as_bytes());
                begin_terminate(&state, &hotkeys, &mut hotkey_engine, &mut pocket_hook, &mut drag_hook, &mut selection_hook, &mut voice_hook, &mut picker_hook, &mut voicecontrol_hook, &mut replay_hook, &mut shelf_hook, &mut buddy_hook, &worker_slot, &worker_exited, &webview_slot, &log, &proxy);
            }
            Event::UserEvent(UserEvent::PowerChanged { sleeping }) => {
                // AppHost.willSleep parity: stop capture before the machine
                // suspends; after resume the /api/state poll restarts it.
                if sleeping {
                    log.append(b"[power] suspending: stopping audio and screen capture\n");
                    audio::stop_active();
                    capture::stop_active();
                    replay_handle.send(replay::Op::PowerSleep);
                } else {
                    log.append(b"[power] resumed\n");
                    // Waking Lab expires transfer caches too (Mac resume parity).
                    pocket_handle.send(pocket::Op::Maintain);
                }
            }
            Event::UserEvent(UserEvent::OsThemeChanged { dark, accent }) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let script = theme::apply_script(&theme::OsTheme { dark, accent });
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::Tray(action)) => match action {
                TrayAction::Show => {
                    window.set_visible(true);
                    window.set_focus();
                }
                TrayAction::TogglePause | TrayAction::Restore => {
                    if let Some((base, token)) = snapshot_target(&state) {
                        let op = if matches!(action, TrayAction::TogglePause) { "pause" } else { "restore" };
                        std::thread::spawn(move || {
                            https::post_command(&base, &token, &serde_json::json!({ "op": op }), Duration::from_secs(5));
                        });
                    }
                }
                TrayAction::ToggleAutostart => {
                    let exe = autostart::current_exe_path().unwrap_or_default();
                    let enabled = !exe.is_empty() && autostart::enabled_for(&exe);
                    let target = !enabled;
                    match autostart::set(target, &exe) {
                        Ok(()) => {
                            tray.set_autostart(target);
                            log.append(format!("[autostart] {}\n", if target { "enabled" } else { "disabled" }).as_bytes());
                        }
                        Err(error) => {
                            log.append(format!("[autostart] toggle failed: {error}\n").as_bytes());
                            let english_now = state.lock().unwrap().english;
                            let t = |zh: &'static str, en: &'static str| -> &'static str { if english_now { en } else { zh } };
                            win::alert(&error, t("无法更改开机自启", "Cannot Change Start at Login"), true);
                        }
                    }
                }
                TrayAction::Quit => begin_terminate(&state, &hotkeys, &mut hotkey_engine, &mut pocket_hook, &mut drag_hook, &mut selection_hook, &mut voice_hook, &mut picker_hook, &mut voicecontrol_hook, &mut replay_hook, &mut shelf_hook, &mut buddy_hook, &worker_slot, &worker_exited, &webview_slot, &log, &proxy),
            },
            Event::UserEvent(UserEvent::WorkerExited { code }) => {
                worker_exited.store(true, Ordering::SeqCst);
                worker_slot.lock().unwrap().take();
                let terminating = state.lock().unwrap().terminating;
                if terminating {
                    // Update install: the worker (and its restore chain) is
                    // done — launch the staged installer outside our job
                    // object and exit. The Inno flags close/restart the app.
                    if let Some(setup) = pending_setup.take() {
                        let path = std::path::PathBuf::from(&setup);
                        match updater::launch_installer(&path) {
                            Ok(()) => log.append(b"[updater] installer launched; exiting shell\n"),
                            Err(error) => log.append(format!("[updater] installer launch failed: {error}\n").as_bytes()),
                        }
                    }
                    let english_now = state.lock().unwrap().english;
                    if code != Some(0) {
                        show_worker_exit_dialog(&data_dir, &log_path, english_now, true);
                    }
                    save_bounds(&window, last_normal.clone(), &data_dir);
                    *control_flow = ControlFlow::Exit;
                } else {
                    // Unexpected worker death: stop polling and hotkeys,
                    // report, keep the window alive (the page shows the
                    // service-error state).
                    state.lock().unwrap().poll_generation += 1;
                    hotkeys.lock().unwrap().terminating = false;
                    hotkey_engine.stop();
                    let english_now = state.lock().unwrap().english;
                    show_worker_exit_dialog(&data_dir, &log_path, english_now, code != Some(0));
                }
            }
            Event::UserEvent(UserEvent::QuitStillRestoring) => {
                let english_now = state.lock().unwrap().english;
                let t = |zh: &'static str, en: &'static str| -> &'static str { if english_now { en } else { zh } };
                let title = t("仍在恢复键盘灯效", "Restoring Keyboard Lighting");
                let body = t(
                    "原始备份已保存。请保持键盘连接，应用将在恢复流程结束后退出。",
                    "The original backup is saved. Keep the keyboard connected. The app will quit when restoration finishes.",
                );
                // Own thread: the watchdog dialog must not stall the loop
                // servicing the WorkerExited event.
                std::thread::spawn(move || win::alert(body, title, false));
            }
            Event::UserEvent(UserEvent::QaProbe) => {
                if let Some(webview) = webview_slot.borrow().as_ref() {
                    let log = log.clone();
                    let _ = webview.evaluate_script_with_callback(
                        "JSON.stringify({title: document.title, ipc: typeof window.ipc, audioBridge: !!(window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.audioControl), codexKeysExposed: !!window.webkit.messageHandlers.codexKeys, exiting: !!window.__AIR_EXITING__, osTheme: document.documentElement.dataset.osTheme || null, osThemeSystem: document.documentElement.dataset.osThemeSystem || null, accent: getComputedStyle(document.documentElement).getPropertyValue('--accent').trim(), darkPanel: getComputedStyle(document.documentElement).getPropertyValue('--panel').trim(), appearanceSelect: document.querySelector('select[aria-label=\"外观\"], select[aria-label=\"Appearance\"]')?.value ?? null})",
                        move |result| {
                            let line = format!("[QA] {}\n", result);
                            eprint!("{}", line);
                            log.append(line.as_bytes());
                        },
                    );
                }
            }
            Event::UserEvent(UserEvent::FunctionKey { mac, down }) => {
                if let Some(name) = keymap::function_key_name(mac) {
                    if let Some(webview) = webview_slot.borrow().as_ref() {
                        let phase = if down { "down" } else { "up" };
                        let script = format!(
                            "window.dispatchEvent(new CustomEvent('nuphylab:function-key',{{detail:{{code:'{}',phase:'{}'}}}}));",
                            name, phase
                        );
                        let _ = webview.evaluate_script(&script);
                    }
                }
            }
            Event::UserEvent(UserEvent::QaAutoQuit) => {
                begin_terminate(&state, &hotkeys, &mut hotkey_engine, &mut pocket_hook, &mut drag_hook, &mut selection_hook, &mut voice_hook, &mut picker_hook, &mut voicecontrol_hook, &mut replay_hook, &mut shelf_hook, &mut buddy_hook, &worker_slot, &worker_exited, &webview_slot, &log, &proxy);
            }
            Event::WindowEvent { window_id, event: WindowEvent::Focused(focused), .. } if window_id == window.id() => {
                // applicationDidBecomeActive/ResignActive parity: the editor
                // gate only suppresses hotkeys while our own window is active.
                hotkeys.lock().unwrap().window_focused = focused;
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if window_id == window.id() => {
                // Closing the window hides to tray; quitting runs the restore
                // chain from the tray menu (applicationShouldTerminateAfterLastWindowClosed = false).
                save_bounds(&window, last_normal.clone(), &data_dir);
                window.set_visible(false);
            }
            Event::WindowEvent { window_id, event: WindowEvent::Moved(position), .. } if window_id == window.id() => {
                if !window.is_maximized() {
                    let size = window.inner_size();
                    last_normal = Some(WindowBounds { x: position.x, y: position.y, width: size.width, height: size.height, maximized: false });
                    pending_save = true;
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::Resized(size), .. } if window_id == window.id() => {
                if !window.is_maximized() {
                    if let Ok(position) = window.inner_position() {
                        last_normal = Some(WindowBounds { x: position.x, y: position.y, width: size.width, height: size.height, maximized: false });
                        pending_save = true;
                    }
                }
            }
            // Pocket panel interaction: clicks land on slots (the window never
            // activates, so the foreground app keeps focus for paste targets).
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Pressed, .. }, .. }
                if window_id == pocket_panel.window.id() =>
            {
                if let Some(position) = pocket_panel.cursor_cell() {
                    pocket_handle.send(pocket::Op::PanelClick { position });
                }
            }
            Event::RedrawRequested(window_id) if window_id == pocket_panel.window.id() => {
                if let Ok(guard) = pocket_core.lock() {
                    pocket_panel.repaint(&guard);
                }
            }
            // Desktop Shelf panel: click routes buttons to the worker (selection
            // lives on the panel), wheel scrolls the rows, leave auto-collapses.
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Pressed, .. }, .. }
                if window_id == shelf_panel.window.id() =>
            {
                let (x, y) = shelf_panel.client_cursor();
                if let crate::shelf::panel::PanelHit::Button(command) = shelf_panel.click(x, y) {
                    let ids = shelf_panel.selected_ids();
                    shelf.handle.send(shelf::Op::PanelCommand { command: command.into(), ids });
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::MouseWheel { delta, .. }, .. }
                if window_id == shelf_panel.window.id() =>
            {
                let rows = match delta {
                    tao::event::MouseScrollDelta::LineDelta(_, y) => (-y * 120.0) as i32,
                    tao::event::MouseScrollDelta::PixelDelta(position) => -(position.y as i32),
                    _ => 0,
                };
                shelf_panel.wheel(rows);
            }
            Event::WindowEvent { window_id, event: WindowEvent::CursorLeft { .. }, .. }
                if window_id == shelf_panel.window.id() =>
            {
                shelf.handle.send(shelf::Op::PanelCursorLeft);
            }
            Event::RedrawRequested(window_id) if window_id == shelf_panel.window.id() => {
                shelf_panel.draw();
            }
            // Smart Selection overlay: press → start the rubber band, move →
            // repaint, release → normalized region to the worker (which runs
            // the DXGI capture and the request).
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Pressed, .. }, .. }
                if window_id == selection_overlay.window.id() =>
            {
                let (x, y) = selection_overlay.client_cursor();
                selection_overlay.on_mouse_down(x, y);
            }
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Released, .. }, .. }
                if window_id == selection_overlay.window.id() =>
            {
                if let Some(rect) = selection_overlay.on_mouse_up() {
                    selection_handle.send(selection::Op::OverlayCaptured { rect });
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::CursorMoved { .. }, .. }
                if window_id == selection_overlay.window.id() =>
            {
                let (x, y) = selection_overlay.client_cursor();
                selection_overlay.on_mouse_move(x, y);
            }
            Event::RedrawRequested(window_id) if window_id == selection_overlay.window.id() => {
                selection_overlay.repaint();
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. }
                if window_id == selection_overlay.window.id() || window_id == selection_panel.window.id() =>
            {
                if window_id == selection_overlay.window.id() {
                    selection_overlay.hide();
                    selection_handle.send(selection::Op::SelectionCancelled);
                } else {
                    selection_panel.hide();
                }
            }
            // Smart Selection answer panel: button clicks, wheel action
            // switching, Esc dismiss, drag-to-move (position persists).
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Pressed, .. }, .. }
                if window_id == selection_panel.window.id() =>
            {
                let (x, y) = selection_panel.client_cursor();
                let (copy, send, header) = selection_panel.click(x, y);
                if copy {
                    selection_handle.send(selection::Op::PanelCopy);
                } else if send {
                    let text = selection_panel.read_follow_up();
                    if !text.is_empty() {
                        selection_handle.send(selection::Op::PanelFollowUp { text });
                        selection_panel.clear_follow_up();
                        selection_panel.focus_edit();
                    }
                } else if header {
                    let _ = selection_panel.window.drag_window();
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::MouseWheel { .. }, .. }
                if window_id == selection_panel.window.id() =>
            {
                selection_handle.send(selection::Op::PanelSwitch);
            }
            Event::WindowEvent { window_id, event: WindowEvent::KeyboardInput { event: key_event, is_synthetic: _, .. }, .. }
                if window_id == selection_panel.window.id() =>
            {
                if key_event.state == tao::event::ElementState::Pressed && key_event.physical_key == tao::keyboard::KeyCode::Escape {
                    selection_panel.hide();
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::Moved(position), .. }
                if window_id == selection_panel.window.id() && selection_panel.window.is_visible() =>
            {
                selection_handle.send(selection::Op::PanelPosition { x: position.x, y: position.y });
            }
            Event::RedrawRequested(window_id) if window_id == selection_panel.window.id() => {
                selection_panel.repaint();
            }
            // Screen Awareness region overlay: same rubber-band gesture as the
            // smart selection overlay; the rect goes to the assist worker.
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Pressed, .. }, .. }
                if window_id == assist_overlay.window.id() =>
            {
                let (x, y) = assist_overlay.client_cursor();
                assist_overlay.on_mouse_down(x, y);
            }
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Released, .. }, .. }
                if window_id == assist_overlay.window.id() =>
            {
                if let Some(rect) = assist_overlay.on_mouse_up() {
                    assist_handle.send(assist::Op::OverlayCaptured { rect });
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::CursorMoved { .. }, .. }
                if window_id == assist_overlay.window.id() =>
            {
                let (x, y) = assist_overlay.client_cursor();
                assist_overlay.on_mouse_move(x, y);
            }
            Event::RedrawRequested(window_id) if window_id == assist_overlay.window.id() => {
                assist_overlay.repaint();
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. }
                if window_id == assist_overlay.window.id() || window_id == assist_panel.window.id() =>
            {
                if window_id == assist_overlay.window.id() {
                    assist_overlay.hide();
                    assist_handle.send(assist::Op::RegionCancelled);
                } else {
                    assist_panel.hide();
                    assist_handle.send(assist::Op::PanelClose);
                }
            }
            // Screen Awareness panel: button clicks, Esc dismiss (the Edit
            // subclass forwards Enter/Esc itself), drag-to-move via header.
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Pressed, .. }, .. }
                if window_id == assist_panel.window.id() =>
            {
                let (x, y) = assist_panel.client_cursor();
                match assist_panel.click(x, y) {
                    assist::panel::Click::Close => {
                        assist_panel.hide();
                        assist_handle.send(assist::Op::PanelClose);
                    }
                    assist::panel::Click::Header => {
                        let _ = assist_panel.window.drag_window();
                    }
                    assist::panel::Click::Back => assist_handle.send(assist::Op::PanelBack),
                    assist::panel::Click::WindowList => assist_handle.send(assist::Op::PanelWindowList),
                    assist::panel::Click::Region => assist_handle.send(assist::Op::PanelRegion),
                    assist::panel::Click::Quick(index) => assist_handle.send(assist::Op::PanelQuick { kind: index }),
                    assist::panel::Click::Copy => assist_handle.send(assist::Op::PanelCopy),
                    assist::panel::Click::Send => {
                        let text = assist_panel.read_question();
                        if !text.is_empty() {
                            assist_handle.send(assist::Op::PanelAsk { text });
                            assist_panel.clear_question();
                            assist_panel.focus_edit();
                        }
                    }
                    assist::panel::Click::WindowRow(index) => assist_handle.send(assist::Op::PanelWindowSelected { index }),
                    assist::panel::Click::None => {}
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::KeyboardInput { event: key_event, is_synthetic: _, .. }, .. }
                if window_id == assist_panel.window.id() =>
            {
                if key_event.state == tao::event::ElementState::Pressed && key_event.physical_key == tao::keyboard::KeyCode::Escape {
                    assist_panel.hide();
                    assist_handle.send(assist::Op::PanelClose);
                }
            }
            Event::RedrawRequested(window_id) if window_id == assist_panel.window.id() => {
                assist_panel.repaint();
            }
            // Color Picker loupe: mouse movement refreshes the sampled patch,
            // a click confirms the pick, Esc cancels.
            Event::WindowEvent { window_id, event: WindowEvent::CursorMoved { .. }, .. }
                if window_id == picker_loupe.window.id() =>
            {
                picker_loupe.sample_at_cursor();
            }
            Event::WindowEvent { window_id, event: WindowEvent::MouseInput { button: tao::event::MouseButton::Left, state: tao::event::ElementState::Pressed, .. }, .. }
                if window_id == picker_loupe.window.id() =>
            {
                picker_loupe.confirm();
            }
            Event::WindowEvent { window_id, event: WindowEvent::KeyboardInput { event: key_event, is_synthetic: _, .. }, .. }
                if window_id == picker_loupe.window.id() =>
            {
                if key_event.state == tao::event::ElementState::Pressed && key_event.physical_key == tao::keyboard::KeyCode::Escape {
                    picker.handle.send(colorpicker::Op::SampleCancel);
                }
            }
            Event::RedrawRequested(window_id) if window_id == picker_loupe.window.id() => {
                picker_loupe.repaint();
            }
            Event::RedrawRequested(window_id) if window_id == picker_notice.window.id() => {
                picker_notice.repaint();
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. }
                if window_id == picker_loupe.window.id() =>
            {
                picker_loupe.hide();
                picker.handle.send(colorpicker::Op::SampleCancel);
            }
            Event::LoopDestroyed => {
                if pending_save {
                    save_bounds(&window, last_normal.clone(), &data_dir);
                }
            }
            _ => {}
        }
        if pending_save && last_bounds_write.elapsed() >= Duration::from_secs(1) {
            last_bounds_write = Instant::now();
            pending_save = false;
            save_bounds(&window, last_normal.clone(), &data_dir);
        }
    });
}
