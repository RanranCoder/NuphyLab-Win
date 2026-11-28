// Screen-edge drop trigger for the desktop shelf (Mac ShelfDragTrigger
// parity, redesigned for Windows): a thin always-on-top strip along the top
// center ("notch") or a chosen screen edge. The strip uses a color-key
// layered window, so it is invisible until a drag hovers it — then it grows
// and shows the drop hint. OLE IDropTarget (dragconvert::menu pattern: the
// window thread owns an STA apartment and a message pump; the vtables are
// hand-declared because windows-sys ships flat bindings).

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, GetMonitorInfoW, InvalidateRect,
    MonitorFromWindow, SetBkMode, SetTextColor, DT_CENTER, DT_SINGLELINE, DT_VCENTER, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT, TRANSPARENT,
};
use windows_sys::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::{OleInitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop, CF_HDROP, DROPEFFECT_COPY};
use windows_sys::Win32::UI::Shell::DragQueryFileW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowRect, RegisterClassW, SetLayeredWindowAttributes,
    SetWindowPos, ShowWindow, TranslateMessage, DestroyWindow, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, LWA_COLORKEY,
    SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_PAINT, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, PostThreadMessageW,
};
use windows_sys::core::GUID;

use super::Op;

const STRIP_IDLE: i32 = 6;
const STRIP_ACTIVE: i32 = 26;
const NOTCH_WIDTH: i32 = 420;
const COLOR_KEY: u32 = 0x00FF00FF; // magenta, COLORREF 0x00BBGGRR

// Thread messages driving the strip thread (WM_APP + n).
const TRIGGER_CONFIGURE: u32 = 0x8000 + 1;
const TRIGGER_SHUTDOWN: u32 = 0x8000 + 2;

struct TriggerEnvironment {
    hwnd: HWND,
    events: Sender<Op>,
    expanded: bool,
}

thread_local! {
    static ENVIRONMENT: std::cell::RefCell<Option<TriggerEnvironment>> = const { std::cell::RefCell::new(None) };
}

/// Geometry request computed by the worker thread from the settings.
#[derive(Clone, Debug, PartialEq)]
pub enum Placement {
    Notch,
    Left,
    Right,
    Top,
    Bottom,
}

impl Placement {
    /// notch=true wins over the edge choice (Mac triggerConfig signature).
    pub fn resolve(notch: bool, edge: &str) -> Option<Placement> {
        if notch {
            return Some(Placement::Notch);
        }
        match edge {
            "left" => Some(Placement::Left),
            "right" => Some(Placement::Right),
            "top" => Some(Placement::Top),
            "bottom" => Some(Placement::Bottom),
            _ => None,
        }
    }
}

/// Spawns the strip thread. Returns the thread id used to post window
/// messages from the worker.
pub fn spawn_strip(events: Sender<Op>, thread_id_slot: std::sync::Arc<std::sync::atomic::AtomicU32>) {
    std::thread::Builder::new()
        .name("shelf-trigger".into())
        .spawn(move || unsafe {
            // STA apartment: required before RegisterDragDrop on this thread.
            OleInitialize(std::ptr::null());
            let instance = GetModuleHandleW(std::ptr::null());
            let class_name: Vec<u16> = "NuPhyLabShelfTrigger\0".encode_utf16().collect();
            let class = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&class);
            let title: Vec<u16> = "NuPhyLab Shelf Trigger\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(
                (WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as u32,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                -STRIP_ACTIVE * 4,
                -STRIP_ACTIVE * 4,
                NOTCH_WIDTH,
                STRIP_IDLE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            SetLayeredWindowAttributes(hwnd, COLOR_KEY, 0, LWA_COLORKEY);
            register_drop_target(hwnd);
            ENVIRONMENT.with(|cell| {
                *cell.borrow_mut() = Some(TriggerEnvironment { hwnd, events, expanded: false });
            });
            thread_id_slot.store(windows_sys::Win32::System::Threading::GetCurrentThreadId(), std::sync::atomic::Ordering::SeqCst);
            let mut message: windows_sys::Win32::UI::WindowsAndMessaging::MSG = std::mem::zeroed();
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                if message.message == TRIGGER_SHUTDOWN {
                    break;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            RevokeDragDrop(hwnd);
            DestroyWindow(hwnd);
        })
        .expect("shelf trigger thread");
}

/// Posts a configuration change to the strip thread (worker side).
pub fn configure(thread_id: u32, visible: bool, placement: &Placement) {
    unsafe {
        PostThreadMessageW(thread_id, TRIGGER_CONFIGURE, visible as usize, placement_code(placement) as isize);
    }
}

pub fn shutdown(thread_id: u32) {
    unsafe {
        PostThreadMessageW(thread_id, TRIGGER_SHUTDOWN, 0, 0);
    }
}

fn placement_code(placement: &Placement) -> i32 {
    match placement {
        Placement::Notch => 0,
        Placement::Left => 1,
        Placement::Right => 2,
        Placement::Top => 3,
        Placement::Bottom => 4,
    }
}

fn placement_from_code(code: isize) -> Placement {
    match code {
        1 => Placement::Left,
        2 => Placement::Right,
        3 => Placement::Top,
        4 => Placement::Bottom,
        _ => Placement::Notch,
    }
}

static REGISTERED: OnceLock<()> = OnceLock::new();

unsafe extern "system" fn wnd_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == TRIGGER_CONFIGURE {
        REGISTERED.get_or_init(|| ());
        configure_strip(hwnd, wparam != 0, &placement_from_code(lparam));
        return 0;
    }
    match message {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

/// Repositions the strip for the current placement; hides it when disabled.
unsafe fn configure_strip(hwnd: HWND, visible: bool, placement: &Placement) {
    if !visible {
        ShowWindow(hwnd, SW_HIDE);
        return;
    }
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY);
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return;
    }
    let area = info.rcWork;
    let (left, top, width, height) = match placement {
        Placement::Notch => (
            area.left + ((area.right - area.left) - NOTCH_WIDTH) / 2,
            area.top,
            NOTCH_WIDTH,
            STRIP_IDLE,
        ),
        Placement::Left => (area.left, area.top, STRIP_IDLE, area.bottom - area.top),
        Placement::Right => (area.right - STRIP_IDLE, area.top, STRIP_IDLE, area.bottom - area.top),
        Placement::Top => (area.left, area.top, area.right - area.left, STRIP_IDLE),
        Placement::Bottom => (area.left, area.bottom - STRIP_IDLE, area.right - area.left, STRIP_IDLE),
    };
    ENVIRONMENT.with(|cell| {
        if let Some(environment) = cell.borrow_mut().as_mut() {
            environment.expanded = false;
        }
    });
    SetWindowPos(hwnd, HWND_TOPMOST, left, top, width, height, SWP_NOACTIVATE);
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    InvalidateRect(hwnd, std::ptr::null(), 1);
}

/// Expands the strip while a drag hovers it (drop hint visible).
unsafe fn expand(hwnd: HWND, expand_to: bool) {
    let changed = ENVIRONMENT.with(|cell| {
        let mut changed = false;
        if let Some(environment) = cell.borrow_mut().as_mut() {
            changed = environment.expanded != expand_to;
            environment.expanded = expand_to;
        }
        changed
    });
    if !changed {
        return;
    }
    let mut rect: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return;
    }
    let area = info.rcWork;
    let at_top_edge = rect.top <= area.top + 2;
    let at_left_edge = rect.left <= area.left + 2;
    let at_right_edge = rect.right >= area.right - 2;
    let at_bottom_edge = rect.bottom >= area.bottom - 2;
    let (left, top, new_width, new_height) = if width < height {
        // Vertical strip on the left or right edge.
        if at_right_edge {
            (rect.right - STRIP_ACTIVE, rect.top, STRIP_ACTIVE, height)
        } else if at_left_edge {
            (rect.left, rect.top, STRIP_ACTIVE, height)
        } else {
            (rect.left, rect.top, width, height)
        }
    } else if at_bottom_edge {
        (rect.left, rect.bottom - STRIP_ACTIVE, width, STRIP_ACTIVE)
    } else if at_top_edge {
        (rect.left, rect.top, width, STRIP_ACTIVE)
    } else {
        (rect.left, rect.top, width, height)
    };
    SetWindowPos(hwnd, HWND_TOPMOST, left, top, new_width, new_height, SWP_NOACTIVATE);
    InvalidateRect(hwnd, std::ptr::null(), 1);
}

unsafe fn paint(hwnd: HWND) {
    let expanded = ENVIRONMENT.with(|cell| cell.borrow().as_ref().map(|environment| environment.expanded).unwrap_or(false));
    let mut paint: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut paint);
    // The color key makes every background pixel transparent; only the hint
    // text painted in a different color stays visible.
    let brush = CreateSolidBrush(COLOR_KEY);
    FillRect(hdc, &paint.rcPaint, brush);
    DeleteObject(brush);
    if expanded {
        let mut client: RECT = std::mem::zeroed();
        windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
        let text: Vec<u16> = "松手收下到暂存台 / Release to stash\0".encode_utf16().collect();
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, 0x00FFFFFF); // white, COLORREF 0x00BBGGRR
        DrawTextW(hdc, text.as_ptr(), (text.len() as i32) - 1, &mut client, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
    EndPaint(hwnd, &paint);
}

// ---------------------------------------------------------------------------
// OLE drop target (hand-declared IDropTarget vtable; the shell only needs
// IDropTarget itself, E_NOINTERFACE for everything else).

#[repr(C)]
struct IDataObject {
    vtbl: *const IDataObjectVtbl,
}

#[repr(C)]
struct IDataObjectVtbl {
    query_interface: unsafe extern "system" fn(*mut IDataObject, *const GUID, *mut *mut core::ffi::c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut IDataObject) -> u32,
    release: unsafe extern "system" fn(*mut IDataObject) -> u32,
    get_data: unsafe extern "system" fn(*mut IDataObject, *mut FORMATETC, *mut STGMEDIUM) -> i32,
}

#[repr(C)]
struct DropTargetVtbl {
    query_interface: unsafe extern "system" fn(*mut DropTarget, *const GUID, *mut *mut core::ffi::c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut DropTarget) -> u32,
    release: unsafe extern "system" fn(*mut DropTarget) -> u32,
    drag_enter: unsafe extern "system" fn(*mut DropTarget, *mut IDataObject, u32, POINT, *mut u32) -> i32,
    drag_over: unsafe extern "system" fn(*mut DropTarget, u32, POINT, *mut u32) -> i32,
    drag_leave: unsafe extern "system" fn(*mut DropTarget) -> i32,
    drop: unsafe extern "system" fn(*mut DropTarget, *mut IDataObject, u32, POINT, *mut u32) -> i32,
}

#[repr(C)]
struct DropTarget {
    vtbl: *const DropTargetVtbl,
}

static DROP_TARGET_VTBL: DropTargetVtbl = DropTargetVtbl {
    query_interface: drop_target_query_interface,
    add_ref: drop_target_add_ref,
    release: drop_target_release,
    drag_enter: drop_target_drag_enter,
    drag_over: drop_target_drag_over,
    drag_leave: drop_target_drag_leave,
    drop: drop_target_drop,
};

unsafe extern "system" fn drop_target_query_interface(_this: *mut DropTarget, _iid: *const GUID, _out: *mut *mut core::ffi::c_void) -> i32 {
    0x8000_4002u32 as i32 // E_NOINTERFACE
}

unsafe extern "system" fn drop_target_add_ref(_this: *mut DropTarget) -> u32 {
    2 // leaked singleton; never freed
}

unsafe extern "system" fn drop_target_release(_this: *mut DropTarget) -> u32 {
    1 // leaked singleton; never freed
}

/// Reads the CF_HDROP payload without consuming the drag.
unsafe fn read_file_list(data_object: *mut IDataObject) -> Option<Vec<PathBuf>> {
    let mut format = FORMATETC {
        cfFormat: CF_HDROP,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    };
    let mut medium = STGMEDIUM { tymed: TYMED_HGLOBAL as u32, u: std::mem::zeroed(), pUnkForRelease: std::ptr::null_mut() };
    let get_data = (*(*data_object).vtbl).get_data;
    if get_data(data_object, &mut format, &mut medium) < 0 {
        return None;
    }
    let handle = medium.u.hGlobal;
    let files = (|| {
        let locked = GlobalLock(handle);
        if locked.is_null() {
            return None;
        }
        let count = DragQueryFileW(locked, 0xFFFF_FFFF, std::ptr::null_mut(), 0);
        let mut files = Vec::with_capacity(count as usize);
        for index in 0..count {
            let length = DragQueryFileW(locked, index, std::ptr::null_mut(), 0);
            if length == 0 {
                continue;
            }
            let mut buffer = vec![0u16; length as usize + 1];
            let written = DragQueryFileW(locked, index, buffer.as_mut_ptr(), buffer.len() as u32);
            if written > 0 {
                buffer.truncate(written as usize);
                files.push(PathBuf::from(String::from_utf16_lossy(&buffer)));
            }
        }
        GlobalUnlock(handle);
        (!files.is_empty()).then_some(files)
    })();
    ReleaseStgMedium(&mut medium);
    files
}

unsafe extern "system" fn drop_target_drag_enter(
    _this: *mut DropTarget,
    data_object: *mut IDataObject,
    _key_state: u32,
    _point: POINT,
    effect: *mut u32,
) -> i32 {
    let Some(_) = read_file_list(data_object) else {
        *effect = 0;
        return 0;
    };
    ENVIRONMENT.with(|cell| {
        if let Some(environment) = cell.borrow().as_ref() {
            expand(environment.hwnd, true);
        }
    });
    *effect = DROPEFFECT_COPY;
    0
}

unsafe extern "system" fn drop_target_drag_over(_this: *mut DropTarget, _key_state: u32, _point: POINT, effect: *mut u32) -> i32 {
    *effect = DROPEFFECT_COPY;
    0
}

unsafe extern "system" fn drop_target_drag_leave(_this: *mut DropTarget) -> i32 {
    ENVIRONMENT.with(|cell| {
        if let Some(environment) = cell.borrow().as_ref() {
            expand(environment.hwnd, false);
        }
    });
    0
}

unsafe extern "system" fn drop_target_drop(
    _this: *mut DropTarget,
    data_object: *mut IDataObject,
    _key_state: u32,
    _point: POINT,
    effect: *mut u32,
) -> i32 {
    let files = read_file_list(data_object);
    let mut accepted = false;
    ENVIRONMENT.with(|cell| {
        if let Some(environment) = cell.borrow().as_ref() {
            expand(environment.hwnd, false);
            if let Some(files) = files {
                let _ = environment.events.send(Op::Collect { paths: files });
                accepted = true;
            }
        }
    });
    *effect = if accepted { DROPEFFECT_COPY } else { 0 };
    0
}

unsafe fn register_drop_target(hwnd: HWND) {
    let target = Box::new(DropTarget { vtbl: &DROP_TARGET_VTBL });
    RegisterDragDrop(hwnd, Box::into_raw(target) as *mut DropTarget as *mut core::ffi::c_void);
}
