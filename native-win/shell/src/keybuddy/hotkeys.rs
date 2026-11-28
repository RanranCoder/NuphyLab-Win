// Key Buddy event tap (colorpicker::hotkeys pattern — each module owns its
// hooks): while enabled, every physical keyboard press and pointer gesture
// feeds the desktop cat. Injected strokes never animate the cat; mouse
// moves are forwarded as screen coordinates and throttled by the worker.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT,
    MSLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_RBUTTONDOWN, WM_MBUTTONDOWN,
};

use super::Op;

const LLKHF_INJECTED: u32 = 0x10;
const LLMHF_INJECTED: u32 = 0x1;
/// Extended-key flag in the low-level hook struct (left/right resolution).
const LLKHF_EXTENDED: u32 = 0x1;

#[derive(Default)]
pub struct BuddyHookRuntime {
    pub enabled: bool,
    pub hook_active: bool,
    last_pointer_ms: Arc<AtomicU64>,
}

impl BuddyHookRuntime {
    pub fn new() -> BuddyHookRuntime {
        BuddyHookRuntime { enabled: false, hook_active: false, last_pointer_ms: Arc::new(AtomicU64::new(0)) }
    }

    fn pointer_throttled(&self) -> bool {
        let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        let previous = self.last_pointer_ms.load(Ordering::Relaxed);
        if millis.saturating_sub(previous) < 30 {
            return false;
        }
        self.last_pointer_ms.store(millis, Ordering::Relaxed);
        true
    }
}

thread_local! {
    static CONTEXT: std::cell::RefCell<Option<HookContext>> = const { std::cell::RefCell::new(None) };
}

struct HookContext {
    runtime: Arc<Mutex<BuddyHookRuntime>>,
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
    let extended = info.flags & LLKHF_EXTENDED != 0;
    CONTEXT.with(|cell| {
        let Ok(context) = cell.try_borrow() else { return };
        let Some(context) = context.as_ref() else { return };
        let Ok(runtime) = context.runtime.try_lock() else { return };
        if !runtime.enabled {
            return;
        }
        let _ = context.decisions.send(Op::Key { vk, extended, down });
    });
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn mouse_callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let info = &*(lparam as *const MSLLHOOKSTRUCT);
    if info.flags & LLMHF_INJECTED != 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let message = wparam as u32;
    let pt = (info.pt.x, info.pt.y);
    CONTEXT.with(|cell| {
        let Ok(context) = cell.try_borrow() else { return };
        let Some(context) = context.as_ref() else { return };
        let Ok(runtime) = context.runtime.try_lock() else { return };
        if !runtime.enabled {
            return;
        }
        let op = match message {
            WM_MOUSEMOVE => {
                if !runtime.pointer_throttled() {
                    return;
                }
                Op::PointerMove { x: pt.0, y: pt.1 }
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => Op::PointerClick { x: pt.0, y: pt.1 },
            _ => return,
        };
        let _ = context.decisions.send(op);
    });
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

pub struct BuddyHook {
    runtime: Arc<Mutex<BuddyHookRuntime>>,
    thread: Option<HookHandle>,
}

struct HookHandle {
    thread_id: u32,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl BuddyHook {
    pub fn new(runtime: Arc<Mutex<BuddyHookRuntime>>) -> BuddyHook {
        BuddyHook { runtime, thread: None }
    }

    pub fn start(&mut self, decisions: Sender<Op>) {
        if self.thread.is_some() {
            return;
        }
        {
            let mut runtime = self.runtime.lock().unwrap();
            runtime.hook_active = true;
        }
        let runtime = self.runtime.clone();
        let (ready_sender, ready_receiver) = std::sync::mpsc::channel::<Option<u32>>();
        let handle = std::thread::Builder::new()
            .name("keybuddy-hook".into())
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
            .expect("key buddy hook thread");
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

    #[test]
    fn pointer_throttle_drops_rapid_moves() {
        let runtime = BuddyHookRuntime::new();
        assert!(runtime.pointer_throttled(), "the first move goes through");
        assert!(!runtime.pointer_throttled(), "moves within 30ms are dropped");
        runtime.last_pointer_ms.store(0, Ordering::Relaxed);
        assert!(runtime.pointer_throttled(), "a reset window goes through again");
    }
}
