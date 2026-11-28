// Desktop shelf shortcut engine: one thread hosting a WH_KEYBOARD_LL and a
// WH_MOUSE_LL hook (colorpicker::hotkeys pattern — each module owns its
// hook). Three actions (shelf / clipboard / batch) configured as VK + MOD_*
// flags or XBUTTON chords. Injected strokes never trigger. While a shortcut
// recording session is live the hooks swallow keys and report the captured
// chord; Esc cancels the recording.

use std::collections::HashSet;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT,
    MSLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use super::Op;

const LLKHF_INJECTED: u32 = 0x10;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_XBUTTON1: u16 = 0x05;
pub const VK_XBUTTON2: u16 = 0x06;

pub const MOD_ALT: u64 = 0x1;
pub const MOD_CONTROL: u64 = 0x2;
pub const MOD_SHIFT: u64 = 0x4;
pub const MOD_WIN: u64 = 0x8;

fn modifier_pressed(vk: i32) -> bool {
    unsafe { GetAsyncKeyState(vk) as u16 & 0x8000 != 0 }
}

fn held_modifiers() -> u64 {
    let mut flags = 0u64;
    if modifier_pressed(0x10) || modifier_pressed(0xA0) || modifier_pressed(0xA1) {
        flags |= MOD_SHIFT;
    }
    if modifier_pressed(0x11) || modifier_pressed(0xA2) || modifier_pressed(0xA3) {
        flags |= MOD_CONTROL;
    }
    if modifier_pressed(0x12) || modifier_pressed(0xA4) || modifier_pressed(0xA5) {
        flags |= MOD_ALT;
    }
    if modifier_pressed(0x5B) || modifier_pressed(0x5C) {
        flags |= MOD_WIN;
    }
    flags
}

/// The three shelf actions, in registration order.
pub const ACTIONS: [&str; 3] = ["shelf", "clipboard", "batch"];

#[derive(Default, Clone, Copy)]
pub struct Chord {
    pub key_vk: Option<u16>,
    pub key_modifiers: u64,
    pub mouse_button: Option<u16>,
    pub mouse_modifiers: u64,
}

impl Chord {
    pub fn empty(&self) -> bool {
        self.key_vk.is_none() && self.mouse_button.is_none()
    }

    pub fn matches(&self, vk: u16, modifiers: u64) -> bool {
        self.key_vk == Some(vk) && modifiers == self.key_modifiers
    }

    pub fn matches_mouse(&self, button: u16, modifiers: u64) -> bool {
        self.mouse_button == Some(button) && modifiers == self.mouse_modifiers
    }
}

/// Hook-facing runtime: the configured chords plus the recording state.
pub struct ShelfHookRuntime {
    pub enabled: bool,
    pub chords: [Chord; 3],
    pub recording: bool,
    pub hook_active: bool,
    /// The floating panel is up: Esc closes it (the panel window never takes
    /// keyboard focus, so the hook delivers Esc on its behalf).
    pub panel_open: bool,
    down: HashSet<u16>,
}

impl ShelfHookRuntime {
    pub fn new() -> ShelfHookRuntime {
        ShelfHookRuntime { enabled: false, chords: [Chord::default(); 3], recording: false, hook_active: false, panel_open: false, down: HashSet::new() }
    }
}

/// Decisions the hook hands to the shelf worker thread.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// A configured shortcut fired.
    Action(&'static str),
    /// Esc while the panel is open: close it.
    Close,
    /// Esc during recording: cancel.
    Cancel,
    /// A shortcut-recording session captured a chord.
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10 | 0xA0 | 0xA1 | 0x11 | 0xA2 | 0xA3 | 0x12 | 0xA4 | 0xA5 | 0x5B | 0x5C)
}

/// Pure keyboard matcher (unit-tested): returns (swallow, decision).
pub fn handle_key_event(runtime: &mut ShelfHookRuntime, vk: u16, down: bool, fresh: bool, modifiers: u64) -> (bool, Option<Decision>) {
    if runtime.recording {
        if down {
            if vk == VK_ESCAPE {
                return (true, Some(Decision::Cancel));
            }
            if is_modifier_vk(vk) {
                return (true, None);
            }
            return (true, Some(Decision::Recorded { key_code: vk, modifiers, mouse_button: None }));
        }
        return (true, None);
    }
    if down {
        if vk == VK_ESCAPE && runtime.panel_open {
            return (true, Some(Decision::Close));
        }
        if runtime.enabled && fresh {
            for (index, action) in ACTIONS.iter().enumerate() {
                if runtime.chords[index].matches(vk, modifiers) {
                    return (true, Some(Decision::Action(action)));
                }
            }
        }
        return (false, None);
    }
    (false, None)
}

/// Pure mouse matcher (unit-tested): only XBUTTON1/2 participate.
pub fn handle_mouse_event(runtime: &mut ShelfHookRuntime, button: u16, down: bool, modifiers: u64) -> (bool, Option<Decision>) {
    if runtime.recording {
        if down {
            if button == VK_XBUTTON1 || button == VK_XBUTTON2 {
                return (true, Some(Decision::Recorded { key_code: 0, modifiers, mouse_button: Some(button) }));
            }
            return (false, None);
        }
        return (matches!(button, VK_XBUTTON1 | VK_XBUTTON2), None);
    }
    if down {
        if runtime.enabled {
            for (index, action) in ACTIONS.iter().enumerate() {
                if runtime.chords[index].matches_mouse(button, modifiers) {
                    return (true, Some(Decision::Action(action)));
                }
            }
        }
        return (false, None);
    }
    (false, None)
}

thread_local! {
    static CONTEXT: std::cell::RefCell<Option<HookContext>> = const { std::cell::RefCell::new(None) };
}

struct HookContext {
    runtime: Arc<Mutex<ShelfHookRuntime>>,
    decisions: Sender<Op>,
}

unsafe extern "system" fn keyboard_callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let info = &*(lparam as *const KBDLLHOOKSTRUCT);
    if info.flags & LLKHF_INJECTED != 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
    let up = matches!(wparam as u32, WM_KEYUP | WM_SYSKEYUP);
    if !down && !up {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let vk = info.vkCode as u16;
    let mut swallow = false;
    CONTEXT.with(|cell| {
        let Ok(context) = cell.try_borrow() else { return };
        let Some(context) = context.as_ref() else { return };
        let Ok(mut runtime) = context.runtime.try_lock() else { return };
        let fresh = if down { runtime.down.insert(vk) } else { runtime.down.remove(&vk) };
        let (swallowed, decision) = handle_key_event(&mut runtime, vk, down, fresh, held_modifiers());
        swallow = swallowed;
        if let Some(decision) = decision {
            let op = match decision {
                Decision::Action(action) => Op::HookAction { action },
                Decision::Close => Op::PanelCommand { command: "close".into(), ids: Vec::new() },
                Decision::Cancel => Op::RecordCancelled,
                Decision::Recorded { key_code, modifiers, mouse_button } => Op::Recorded { key_code, modifiers, mouse_button },
            };
            let _ = context.decisions.send(op);
        }
    });
    if swallow {
        1
    } else {
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }
}

unsafe extern "system" fn mouse_callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let info = &*(lparam as *const MSLLHOOKSTRUCT);
    if info.flags & LLKHF_INJECTED != 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let message = wparam as u32;
    if !matches!(message, WM_XBUTTONDOWN | WM_XBUTTONUP) {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let button = if (wparam >> 16) & 0xFFFF == 1 { VK_XBUTTON1 } else { VK_XBUTTON2 };
    let down = message == WM_XBUTTONDOWN;
    let mut swallow = false;
    CONTEXT.with(|cell| {
        let Ok(context) = cell.try_borrow() else { return };
        let Some(context) = context.as_ref() else { return };
        let Ok(mut runtime) = context.runtime.try_lock() else { return };
        let (swallowed, decision) = handle_mouse_event(&mut runtime, button, down, held_modifiers());
        swallow = swallowed;
        if let Some(decision) = decision {
            let op = match decision {
                Decision::Action(action) => Op::HookAction { action },
                Decision::Close => Op::PanelCommand { command: "close".into(), ids: Vec::new() },
                Decision::Cancel => Op::RecordCancelled,
                Decision::Recorded { key_code, modifiers, mouse_button } => Op::Recorded { key_code, modifiers, mouse_button },
            };
            let _ = context.decisions.send(op);
        }
    });
    if swallow {
        1
    } else {
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }
}

/// Independent keyboard+mouse low-level hooks for the desktop shelf.
pub struct ShelfHook {
    runtime: Arc<Mutex<ShelfHookRuntime>>,
    thread: Option<HookHandle>,
}

struct HookHandle {
    thread_id: u32,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ShelfHook {
    pub fn new(runtime: Arc<Mutex<ShelfHookRuntime>>) -> ShelfHook {
        ShelfHook { runtime, thread: None }
    }

    pub fn start(&mut self, decisions: Sender<Op>) {
        if self.thread.is_some() {
            return;
        }
        {
            let mut runtime = self.runtime.lock().unwrap();
            runtime.hook_active = true;
            runtime.down.clear();
        }
        let runtime = self.runtime.clone();
        let (ready_sender, ready_receiver) = std::sync::mpsc::channel::<Option<u32>>();
        let handle = std::thread::Builder::new()
            .name("shelf-hook".into())
            .spawn(move || unsafe {
                CONTEXT.with(|cell| {
                    *cell.borrow_mut() = Some(HookContext { runtime: runtime.clone(), decisions });
                });
                let thread_id = GetCurrentThreadId();
                let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_callback), std::ptr::null_mut(), 0);
                let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_callback), std::ptr::null_mut(), 0);
                if keyboard.is_null() || mouse.is_null() {
                    if !keyboard.is_null() {
                        UnhookWindowsHookEx(keyboard);
                    }
                    if !mouse.is_null() {
                        UnhookWindowsHookEx(mouse);
                    }
                    let _ = ready_sender.send(None);
                    return;
                }
                let _ = ready_sender.send(Some(thread_id));
                let mut message: MSG = std::mem::zeroed();
                while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {}
                UnhookWindowsHookEx(keyboard);
                UnhookWindowsHookEx(mouse);
            })
            .expect("shelf hook thread");
        match ready_receiver.recv() {
            Ok(Some(thread_id)) => self.thread = Some(HookHandle { thread_id, handle: Some(handle) }),
            _ => {
                let _ = handle.join();
                if let Ok(mut runtime) = self.runtime.lock() {
                    runtime.hook_active = false;
                }
            }
        }
    }

    pub fn stop(&mut self) {
        if let Ok(mut runtime) = self.runtime.try_lock() {
            runtime.hook_active = false;
            runtime.enabled = false;
            runtime.recording = false;
            runtime.panel_open = false;
            runtime.down.clear();
        }
        if let Some(mut thread) = self.thread.take() {
            unsafe {
                PostThreadMessageW(thread.thread_id, WM_QUIT, 0, 0);
            }
            if let Some(handle) = thread.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_runtime() -> ShelfHookRuntime {
        let mut runtime = ShelfHookRuntime::new();
        runtime.hook_active = true;
        runtime
    }

    const CTRL: u64 = MOD_CONTROL;

    #[test]
    fn configured_chords_fire_each_action() {
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.chords[0] = Chord { key_vk: Some(0x42), key_modifiers: CTRL | MOD_ALT, mouse_button: None, mouse_modifiers: 0 };
        runtime.chords[1] = Chord { key_vk: Some(0x42), key_modifiers: CTRL | MOD_ALT | MOD_SHIFT, mouse_button: None, mouse_modifiers: 0 };
        runtime.chords[2] = Chord { key_vk: None, key_modifiers: 0, mouse_button: Some(VK_XBUTTON1), mouse_modifiers: 0 };
        let (swallow, decision) = handle_key_event(&mut runtime, 0x42, true, true, CTRL | MOD_ALT);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Action("shelf")));
        let (swallow, decision) = handle_key_event(&mut runtime, 0x42, true, true, CTRL | MOD_ALT | MOD_SHIFT);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Action("clipboard")));
        let (swallow, decision) = handle_mouse_event(&mut runtime, VK_XBUTTON1, true, 0);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Action("batch")));
        // Repeats never re-trigger; wrong chords pass through.
        let (swallow, decision) = handle_key_event(&mut runtime, 0x42, true, false, CTRL | MOD_ALT);
        assert!(!swallow);
        assert!(decision.is_none());
    }

    #[test]
    fn recording_captures_chords_until_esc() {
        let mut runtime = new_runtime();
        runtime.recording = true;
        let (swallow, decision) = handle_key_event(&mut runtime, 0xA2, true, true, 0);
        assert!(swallow);
        assert!(decision.is_none());
        let (swallow, decision) = handle_key_event(&mut runtime, 0x4E, true, true, CTRL);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Recorded { key_code: 0x4E, modifiers: CTRL, mouse_button: None }));
        let (swallow, decision) = handle_key_event(&mut runtime, VK_ESCAPE, true, true, 0);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Cancel));
        let (swallow, decision) = handle_mouse_event(&mut runtime, VK_XBUTTON2, true, MOD_SHIFT);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Recorded { key_code: 0, modifiers: MOD_SHIFT, mouse_button: Some(VK_XBUTTON2) }));
    }
}
