// Voice Input shortcut engine (Windows port of VoiceHotkey, simplified to the
// Windows input model): one thread hosting a WH_KEYBOARD_LL and a WH_MOUSE_LL
// hook. Keyboard shortcuts are VK + MOD_* flags (alt=1, control=2, shift=4;
// the Win key acts as an extra modifier and can never match), mouse shortcuts
// are XBUTTON1/2 + flags. Injected strokes (our own SendInput paste) never
// trigger anything. While a shortcut-recording session is live the hooks
// swallow keys and report the captured chord instead.

use std::collections::HashSet;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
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

/// RegisterHotkey modifier bits (also the settings encoding): alt=1,
/// control=2, shift=4. The Win keys map to bit 8 which `valid_shortcut`
/// never accepts, so holding them blocks any configured chord.
pub const MOD_ALT: u64 = 0x1;
pub const MOD_CONTROL: u64 = 0x2;
pub const MOD_SHIFT: u64 = 0x4;
pub const MOD_WIN: u64 = 0x8;

fn modifier_pressed(vk: i32) -> bool {
    // GetAsyncKeyState returns i16; the high bit is the pressed flag.
    unsafe { GetAsyncKeyState(vk) as u16 & 0x8000 != 0 }
}

/// The currently held modifier flags, polled by the hook thread.
pub fn held_modifiers() -> u64 {
    let mut flags = 0u64;
    if modifier_pressed(VK_SHIFT as i32) {
        flags |= MOD_SHIFT;
    }
    if modifier_pressed(VK_CONTROL as i32) {
        flags |= MOD_CONTROL;
    }
    if modifier_pressed(VK_MENU as i32) {
        flags |= MOD_ALT;
    }
    if modifier_pressed(VK_LWIN as i32) || modifier_pressed(VK_RWIN as i32) {
        flags |= MOD_WIN;
    }
    flags
}

/// Hook-facing runtime: the configured shortcuts plus the recording-session
/// state. The worker mutates config; the hook thread owns the key sets.
pub struct VoiceHookRuntime {
    pub enabled: bool,
    /// Esc cancels a pending insert (the worker mirrors cancellable phases).
    pub cancel_enabled: bool,
    pub key_vk: Option<u16>,
    pub key_modifiers: u64,
    pub mouse_button: Option<u16>,
    pub mouse_modifiers: u64,
    pub recording: bool,
    pub hook_active: bool,
    down: HashSet<u16>,
}

impl VoiceHookRuntime {
    pub fn new() -> VoiceHookRuntime {
        VoiceHookRuntime {
            enabled: false,
            cancel_enabled: false,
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

/// Decisions the hook hands to the voice worker thread.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The configured shortcut fired.
    Toggle,
    /// Esc: cancel the pending session or the shortcut recording.
    Cancel,
    /// A shortcut-recording session captured a chord (Win semantics).
    Recorded { key_code: u16, modifiers: u64, mouse_button: Option<u16> },
}

fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10 | 0xA0 | 0xA1 | 0x11 | 0xA2 | 0xA3 | 0x12 | 0xA4 | 0xA5 | 0x5B | 0x5C)
}

/// Pure keyboard matcher (unit-tested): returns (swallow, decision). The
/// caller keeps `runtime.down` fresh and passes the polled modifier flags.
pub fn handle_key_event(runtime: &mut VoiceHookRuntime, vk: u16, down: bool, fresh: bool, modifiers: u64) -> (bool, Option<Decision>) {
    if runtime.recording {
        if down {
            if vk == VK_ESCAPE {
                return (true, Some(Decision::Cancel));
            }
            if is_modifier_vk(vk) {
                return (true, None);
            }
            // Win keys are modifiers here too; both sides tracked.
            if vk == 0x5B || vk == 0x5C {
                return (true, None);
            }
            return (true, Some(Decision::Recorded { key_code: vk, modifiers, mouse_button: None }));
        }
        return (true, None);
    }
    if down {
        if vk == VK_ESCAPE {
            if runtime.cancel_enabled {
                return (true, Some(Decision::Cancel));
            }
            return (false, None);
        }
        if runtime.enabled && runtime.key_vk == Some(vk) && fresh && modifiers == runtime.key_modifiers {
            return (true, Some(Decision::Toggle));
        }
        return (false, None);
    }
    (false, None)
}

/// Pure mouse matcher (unit-tested): only XBUTTON1/2 participate.
pub fn handle_mouse_event(runtime: &mut VoiceHookRuntime, button: u16, down: bool, modifiers: u64) -> (bool, Option<Decision>) {
    if runtime.recording {
        if down {
            if button == VK_XBUTTON1 || button == VK_XBUTTON2 {
                return (true, Some(Decision::Recorded { key_code: 0, modifiers, mouse_button: Some(button) }));
            }
            return (false, None);
        }
        // Claimed side-button releases stay swallowed.
        return (matches!(button, VK_XBUTTON1 | VK_XBUTTON2), None);
    }
    if down {
        if runtime.enabled && runtime.mouse_button == Some(button) && modifiers == runtime.mouse_modifiers {
            return (true, Some(Decision::Toggle));
        }
        return (false, None);
    }
    (false, None)
}

thread_local! {
    static CONTEXT: std::cell::RefCell<Option<HookContext>> = const { std::cell::RefCell::new(None) };
}

struct HookContext {
    runtime: Arc<Mutex<VoiceHookRuntime>>,
    decisions: Sender<Op>,
}

unsafe extern "system" fn keyboard_callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let info = &*(lparam as *const KBDLLHOOKSTRUCT);
    // Our own paste keystrokes and HIDBridge injections never trigger actions.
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
                Decision::Toggle => Op::HotkeyToggle,
                Decision::Cancel => Op::HotkeyCancel,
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
    // XBUTTON messages pack the button index (1/2) in the high word.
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
                Decision::Toggle => Op::HotkeyToggle,
                Decision::Cancel => Op::HotkeyCancel,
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

/// Independent keyboard+mouse low-level hooks for Voice Input, following the
/// pocket/dragconvert/selection hook pattern (each module owns its hook).
pub struct VoiceHook {
    runtime: Arc<Mutex<VoiceHookRuntime>>,
    thread: Option<HookHandle>,
}

struct HookHandle {
    thread_id: u32,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl VoiceHook {
    pub fn new(runtime: Arc<Mutex<VoiceHookRuntime>>) -> VoiceHook {
        VoiceHook { runtime, thread: None }
    }

    #[allow(dead_code)] // field-support probe, same as the other hook modules
    pub fn is_active(&self) -> bool {
        self.runtime.lock().map(|runtime| runtime.hook_active).unwrap_or(false)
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
            .name("voice-hook".into())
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
            .expect("voice hook thread");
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
            runtime.cancel_enabled = false;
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

    fn new_runtime() -> VoiceHookRuntime {
        let mut runtime = VoiceHookRuntime::new();
        runtime.hook_active = true;
        runtime
    }

    const ALT: u64 = MOD_ALT;
    const CTRL: u64 = MOD_CONTROL;
    const SHIFT: u64 = MOD_SHIFT;

    #[test]
    fn keyboard_chord_matches_exact_modifiers_only() {
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.key_vk = Some(0x4B); // K
        runtime.key_modifiers = CTRL | SHIFT;
        let (swallow, decision) = handle_key_event(&mut runtime, 0x4B, true, true, CTRL | SHIFT);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Toggle));
        // Wrong chord passes through untouched.
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.key_vk = Some(0x4B);
        runtime.key_modifiers = CTRL | SHIFT;
        let (swallow, decision) = handle_key_event(&mut runtime, 0x4B, true, true, CTRL);
        assert!(!swallow);
        assert!(decision.is_none());
        // Extra modifiers (Win key) never match.
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.key_vk = Some(0x4B);
        runtime.key_modifiers = CTRL | SHIFT;
        let (swallow, decision) = handle_key_event(&mut runtime, 0x4B, true, true, CTRL | SHIFT | MOD_WIN);
        assert!(!swallow);
        assert!(decision.is_none());
    }

    #[test]
    fn keyboard_shortcut_ignores_repeats_and_disabled_state() {
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.key_vk = Some(0x4B);
        runtime.key_modifiers = 0;
        let (swallow, decision) = handle_key_event(&mut runtime, 0x4B, true, false, 0);
        assert!(!swallow, "autorepeat must not re-trigger");
        assert!(decision.is_none());
        let mut runtime = new_runtime();
        runtime.key_vk = Some(0x4B);
        let (swallow, decision) = handle_key_event(&mut runtime, 0x4B, true, true, 0);
        assert!(!swallow);
        assert!(decision.is_none());
    }

    #[test]
    fn mouse_side_button_fires_and_left_click_passes() {
        let mut runtime = new_runtime();
        runtime.enabled = true;
        runtime.mouse_button = Some(VK_XBUTTON2);
        let (swallow, decision) = handle_mouse_event(&mut runtime, VK_XBUTTON2, true, 0);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Toggle));
        let (swallow, decision) = handle_mouse_event(&mut runtime, 0x01, true, 0); // left
        assert!(!swallow);
        assert!(decision.is_none());
    }

    #[test]
    fn recording_captures_keyboard_chord_then_ends_on_esc() {
        let mut runtime = new_runtime();
        runtime.recording = true;
        let (swallow, decision) = handle_key_event(&mut runtime, 0xA2, true, true, 0); // LCtrl
        assert!(swallow);
        assert!(decision.is_none(), "modifiers are observed, not recorded");
        let (swallow, decision) = handle_key_event(&mut runtime, 0x4B, true, true, CTRL);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Recorded { key_code: 0x4B, modifiers: CTRL, mouse_button: None }));
        let (swallow, decision) = handle_key_event(&mut runtime, VK_ESCAPE, true, true, 0);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Cancel));
    }

    #[test]
    fn recording_captures_mouse_side_button_only() {
        let mut runtime = new_runtime();
        runtime.recording = true;
        let (swallow, decision) = handle_mouse_event(&mut runtime, VK_XBUTTON1, true, SHIFT);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Recorded { key_code: 0, modifiers: SHIFT, mouse_button: Some(VK_XBUTTON1) }));
        // Left button never becomes a shortcut.
        let (swallow, decision) = handle_mouse_event(&mut runtime, 0x01, true, 0);
        assert!(!swallow);
        assert!(decision.is_none());
        // The recorded side button's release stays swallowed.
        let (swallow, decision) = handle_mouse_event(&mut runtime, VK_XBUTTON1, false, SHIFT);
        assert!(swallow);
        assert!(decision.is_none());
    }

    #[test]
    fn esc_cancels_pending_only_when_enabled() {
        let mut runtime = new_runtime();
        runtime.cancel_enabled = true;
        let (swallow, decision) = handle_key_event(&mut runtime, VK_ESCAPE, true, true, 0);
        assert!(swallow);
        assert_eq!(decision, Some(Decision::Cancel));
        let mut runtime = new_runtime();
        let (swallow, decision) = handle_key_event(&mut runtime, VK_ESCAPE, true, true, 0);
        assert!(!swallow);
        assert!(decision.is_none());
    }
}
