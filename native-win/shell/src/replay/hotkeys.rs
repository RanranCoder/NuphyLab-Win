// Instant Replay shortcut engine (colorpicker::hotkeys pattern — one thread
// hosting WH_KEYBOARD_LL + WH_MOUSE_LL): the save shortcut triggers the clip
// export while recording, side buttons are recordable, Esc cancels recording.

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

pub struct ReplayHookRuntime {
    pub enabled: bool,
    pub key_vk: Option<u16>,
    pub key_modifiers: u64,
    pub mouse_button: Option<u16>,
    pub mouse_modifiers: u64,
    pub recording: bool,
    pub hook_active: bool,
    down: HashSet<u16>,
}

impl ReplayHookRuntime {
    pub fn new() -> ReplayHookRuntime {
        ReplayHookRuntime {
            enabled: false,
            key_vk: None,
            key_modifiers: 0,
            mouse_button: None,
            mouse_modifiers: 0,
            recording: false,
            hook_active: false,
            down: HashSet::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The configured save shortcut fired (recording only).
    Save,
    /// Esc cancels a shortcut recording.
    Cancel,
    /// A shortcut-recording session captured a chord.
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10 | 0xA0 | 0xA1 | 0x11 | 0xA2 | 0xA3 | 0x12 | 0xA4 | 0xA5 | 0x5B | 0x5C)
}

pub fn handle_key_event(runtime: &mut ReplayHookRuntime, vk: u16, down: bool, fresh: bool, modifiers: u64) -> (bool, Option<Decision>) {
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
        if runtime.enabled && runtime.key_vk == Some(vk) && fresh && modifiers == runtime.key_modifiers {
            return (true, Some(Decision::Save));
        }
        return (false, None);
    }
    (false, None)
}

pub fn handle_mouse_event(runtime: &mut ReplayHookRuntime, button: u16, down: bool, modifiers: u64) -> (bool, Option<Decision>) {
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
        if runtime.enabled && runtime.mouse_button == Some(button) && modifiers == runtime.mouse_modifiers {
            return (true, Some(Decision::Save));
        }
        return (false, None);
    }
    (false, None)
}

thread_local! {
    static CONTEXT: std::cell::RefCell<Option<HookContext>> = const { std::cell::RefCell::new(None) };
}

struct HookContext {
    runtime: Arc<Mutex<ReplayHookRuntime>>,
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
                Decision::Save => Op::HotkeySave,
                Decision::Cancel => Op::CancelRecording,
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
                Decision::Save => Op::HotkeySave,
                Decision::Cancel => Op::CancelRecording,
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

pub struct ReplayHook {
    runtime: Arc<Mutex<ReplayHookRuntime>>,
    thread: Option<HookHandle>,
}

struct HookHandle {
    thread_id: u32,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ReplayHook {
    pub fn new(runtime: Arc<Mutex<ReplayHookRuntime>>) -> ReplayHook {
        ReplayHook { runtime, thread: None }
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
            .name("replay-hook".into())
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
            .expect("replay hook thread");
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

    fn new_runtime() -> ReplayHookRuntime {
        let mut runtime = ReplayHookRuntime::new();
        runtime.hook_active = true;
        runtime
    }

    const CTRL: u64 = MOD_CONTROL;

    #[test]
    fn save_fires_on_the_exact_chord_only() {
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.key_vk = Some(0x52); // R
        runtime.key_modifiers = CTRL | MOD_ALT;
        let (swallow, decision) = handle_key_event(&mut runtime, 0x52, true, true, CTRL | MOD_ALT);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Save));
        let (swallow, decision) = handle_key_event(&mut runtime, 0x52, true, false, CTRL | MOD_ALT);
        assert!(!swallow, "repeats never re-save");
        assert!(decision.is_none());
        let (swallow, decision) = handle_key_event(&mut runtime, 0x52, true, true, CTRL);
        assert!(!swallow);
        assert!(decision.is_none());
    }

    #[test]
    fn side_button_press_and_recording_end_on_esc() {
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.mouse_button = Some(VK_XBUTTON1);
        let (swallow, decision) = handle_mouse_event(&mut runtime, VK_XBUTTON1, true, 0);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Save));
        runtime.recording = true;
        let (swallow, decision) = handle_key_event(&mut runtime, VK_ESCAPE, true, true, 0);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Cancel));
        let (swallow, decision) = handle_mouse_event(&mut runtime, VK_XBUTTON2, true, MOD_SHIFT);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Recorded { key_code: 0, modifiers: MOD_SHIFT, mouse_button: Some(VK_XBUTTON2) }));
    }
}
