// Screen Awareness floating panel (Windows port of AssistPanel, GDI-painted
// like the smart selection answer panel): the capture preview, quick question
// buttons (summarize / translate / explain), the streaming answer, a question
// input with follow-ups and a single-window picker list. All display state
// lives on the main thread; the assist worker mutates it through UserEvent
// forwarding. Windows degradations versus the Mac panel: no image toggle
// (Windows has no local OCR, so the image always rides the request when the
// model confirmed image input) and the window list caps at 15 rows.

use std::sync::mpsc::Sender;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tao::event_loop::EventLoop;
use tao::window::{Window, WindowBuilder};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, GetStockObject, InvalidateRect,
    ScreenToClient, SelectObject, SetBkMode, SetTextColor, DEFAULT_GUI_FONT, DT_CALCRECT, DT_END_ELLIPSIS, DT_SINGLELINE,
    DT_VCENTER, DT_WORDBREAK, HDC, HFONT, PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetClientRect, GetCursorPos, GetWindowTextW, ES_AUTOHSCROLL, WS_BORDER, WS_CHILD, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_TABSTOP, WS_VISIBLE,
};

use super::Op;

/// COLORREF helper (windows-sys 0.59 has no RGB macro): 0x00BBGGRR.
fn rgb(r: u32, g: u32, b: u32) -> u32 {
    (r & 0xFF) | ((g & 0xFF) << 8) | ((b & 0xFF) << 16)
}

pub const PANEL_WIDTH: i32 = 440;
pub const PANEL_HEIGHT: i32 = 512;
pub const LIST_ROWS: usize = 15;
const MARGIN: i32 = 14;
const HEADER_H: i32 = 26;
const THUMB_H: i32 = 96;
const EDIT_H: i32 = 30;
const ROW_H: i32 = 28;

const QUICK_LABELS: [&str; 3] = ["总结", "翻译", "解释"];
const QUICK_WIDTH: i32 = 62;

fn scope_rect() -> RECT {
    RECT { left: MARGIN, top: 40, right: PANEL_WIDTH - MARGIN, bottom: 58 }
}

fn thumbnail_rect() -> RECT {
    RECT { left: MARGIN, top: 62, right: PANEL_WIDTH - MARGIN, bottom: 62 + THUMB_H }
}

fn close_rect() -> RECT {
    RECT { left: PANEL_WIDTH - MARGIN - 24, top: 10, right: PANEL_WIDTH - MARGIN, bottom: 34 }
}

/// Context buttons (window picker + region) under the thumbnail.
fn windows_button_rect() -> RECT {
    RECT { left: MARGIN, top: 164, right: MARGIN + 64, bottom: 164 + ROW_H }
}

fn region_button_rect() -> RECT {
    RECT { left: MARGIN + 72, top: 164, right: MARGIN + 72 + 84, bottom: 164 + ROW_H }
}

fn quick_rect(index: usize) -> RECT {
    let left = MARGIN + (QUICK_WIDTH + 8) * index as i32;
    RECT { left, top: 198, right: left + QUICK_WIDTH, bottom: 198 + ROW_H }
}

fn result_rect() -> RECT {
    RECT { left: MARGIN, top: 232, right: PANEL_WIDTH - MARGIN, bottom: 400 }
}

fn copy_button_rect() -> RECT {
    RECT { left: MARGIN, top: 406, right: MARGIN + 100, bottom: 406 + ROW_H }
}

fn send_button_rect() -> RECT {
    RECT { left: PANEL_WIDTH - MARGIN - 64, top: 442, right: PANEL_WIDTH - MARGIN, bottom: 442 + EDIT_H }
}

fn edit_rect() -> RECT {
    RECT { left: MARGIN, top: 442, right: PANEL_WIDTH - MARGIN - 72, bottom: 442 + EDIT_H }
}

fn note_rect() -> RECT {
    RECT { left: MARGIN, top: 478, right: PANEL_WIDTH - MARGIN, bottom: 506 }
}

fn list_row_rect(index: usize) -> RECT {
    let top = 40 + index as i32 * ROW_H;
    RECT { left: MARGIN, top, right: PANEL_WIDTH - MARGIN, bottom: top + ROW_H - 4 }
}

fn point_in(rect: &RECT, x: i32, y: i32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Interaction,
    Windows,
}

/// Where a left click landed (mode-dependent).
#[derive(Debug, PartialEq, Eq)]
pub enum Click {
    None,
    Close,
    Header,
    Back,
    WindowList,
    Region,
    Quick(usize),
    Copy,
    Send,
    WindowRow(usize),
}

thread_local! {
    /// The subclassed Edit control forwards Enter/Esc to the worker through
    /// this channel (installed on the thread that creates the panel).
    static INPUT_SENDER: std::cell::RefCell<Option<Sender<Op>>> = const { std::cell::RefCell::new(None) };
}

const EDIT_SUBCLASS_ID: usize = 0x51EF;

/// Edit-control subclass: Enter asks, Esc closes, everything else passes to
/// the default edit procedure.
unsafe extern "system" fn edit_subclass_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, _ref: usize) -> LRESULT {
    if message == 0x0100 {
        // WM_KEYDOWN
        match (wparam as u32 & 0xFFFF) as u32 {
            key if key == VK_RETURN as u32 => {
                INPUT_SENDER.with(|cell| {
                    if let Some(sender) = cell.borrow().as_ref() {
                        let text = read_edit_text(hwnd as isize);
                        if !text.is_empty() {
                            let _ = sender.send(Op::PanelAsk { text });
                            set_window_text(hwnd as isize, &[]);
                        }
                    }
                });
                return 0;
            }
            key if key == VK_ESCAPE as u32 => {
                INPUT_SENDER.with(|cell| {
                    if let Some(sender) = cell.borrow().as_ref() {
                        let _ = sender.send(Op::PanelClose);
                    }
                });
                return 0;
            }
            _ => {}
        }
    }
    DefSubclassProc(hwnd, message, wparam, lparam)
}

fn read_edit_text(hwnd: isize) -> String {
    unsafe {
        let length = GetWindowTextW(hwnd as _, std::ptr::null_mut(), 0);
        if length <= 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let read = GetWindowTextW(hwnd as _, buffer.as_mut_ptr(), buffer.len() as i32);
        String::from_utf16_lossy(&buffer[..read.max(0) as usize])
    }
}

unsafe fn set_window_text(hwnd: isize, text: &[u16]) {
    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(hwnd as _, text.as_ptr());
}

pub struct Panel {
    pub window: Window,
    hwnd: isize,
    edit_hwnd: isize,
    mode: Mode,
    scope: String,
    status: String,
    note: String,
    captured: bool,
    result: String,
    error: String,
    thumbnail: Option<(Vec<u8>, u32, u32)>, // RGBA pixels + dimensions
    generation: u64,
    windows: Vec<String>,
}

impl Panel {
    pub fn create(event_loop: &EventLoop<crate::UserEvent>, ops: Sender<Op>) -> Panel {
        let window = WindowBuilder::new()
            .with_title("NuPhyLab Screen Awareness")
            .with_visible(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_inner_size(tao::dpi::PhysicalSize::new(PANEL_WIDTH as u32, PANEL_HEIGHT as u32))
            .build(event_loop)
            .expect("assist panel window");
        let hwnd = match window.window_handle().ok().map(|h| h.as_raw()) {
            Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        if hwnd != 0 {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                    hwnd as _,
                    windows_sys::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
                    (WS_EX_TOPMOST | WS_EX_TOOLWINDOW) as isize,
                );
            }
        }
        let edit_hwnd = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class: Vec<u16> = "EDIT\0".encode_utf16().collect();
            let edit = edit_rect();
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                (WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP) as u32 | ES_AUTOHSCROLL as u32,
                edit.left,
                edit.top,
                edit.right - edit.left,
                edit.bottom - edit.top,
                hwnd as _,
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            ) as isize
        };
        if edit_hwnd != 0 {
            INPUT_SENDER.with(|cell| *cell.borrow_mut() = Some(ops));
            unsafe {
                SetWindowSubclass(edit_hwnd as _, Some(edit_subclass_proc), EDIT_SUBCLASS_ID, 0);
            }
        }
        Panel {
            window,
            hwnd,
            edit_hwnd,
            mode: Mode::Interaction,
            scope: String::new(),
            status: String::new(),
            note: String::new(),
            captured: false,
            result: String::new(),
            error: String::new(),
            thumbnail: None,
            generation: 0,
            windows: Vec::new(),
        }
    }

    /// Shows the panel at (x, y), clamped to the virtual desktop, without
    /// stealing focus (Mac nonactivating panel parity).
    pub fn show_at(&mut self, x: i32, y: i32) {
        let (vx, vy, vw, vh) = crate::win::virtual_screen();
        if vw > 0 && vh > 0 {
            let clamped_x = x.clamp(vx, vx + vw - PANEL_WIDTH);
            let clamped_y = y.clamp(vy, vy + vh - PANEL_HEIGHT);
            self.window.set_outer_position(tao::dpi::PhysicalPosition::new(clamped_x, clamped_y));
        }
        self.window.set_visible(true);
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    /// Shows the panel keeping its current position.
    pub fn show_here(&mut self) {
        self.window.set_visible(true);
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    pub fn hide(&mut self) {
        self.window.set_visible(false);
    }

    /// New capture context arrived: back to the interaction view with the
    /// scope label, fresh answer area and an empty question field.
    pub fn set_context(&mut self, scope: &str, note: &str) {
        self.mode = Mode::Interaction;
        self.captured = true;
        self.scope = scope.to_string();
        self.note = note.to_string();
        self.status.clear();
        self.result.clear();
        self.error.clear();
        if self.edit_hwnd != 0 {
            unsafe { set_window_text(self.edit_hwnd, &[]) };
        }
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    /// Capture/ask progress line (empty once settled).
    pub fn set_status(&mut self, status: &str, note: &str) {
        self.status = status.to_string();
        if !note.is_empty() {
            self.note = note.to_string();
        }
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    /// Decodes the capture PNG into a paintable thumbnail (called once per
    /// capture, not per frame).
    pub fn set_thumbnail_png(&mut self, png: &[u8]) {
        if let Ok(decoded) = image::load_from_memory(png) {
            let rgba = decoded.to_rgba8();
            let (width, height) = (rgba.width(), rgba.height());
            self.thumbnail = Some((rgba.into_raw(), width, height));
        }
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    pub fn begin_request(&mut self, generation: u64) {
        self.generation = generation;
        self.result.clear();
        self.error.clear();
        self.status = "正在回答…".into();
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    pub fn append_delta(&mut self, generation: u64, text: &str) {
        if generation != self.generation {
            return; // A superseded stream.
        }
        self.result.push_str(text);
        self.error.clear();
        self.window.request_redraw();
    }

    pub fn finish(&mut self, generation: u64, ok: bool, text: &str) {
        if generation != self.generation {
            return;
        }
        if ok {
            self.result = text.to_string();
            self.error.clear();
            self.status.clear();
        } else {
            self.error = text.to_string();
            self.status.clear();
        }
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    /// The picker list (display rows); switches the panel to list mode.
    pub fn set_windows(&mut self, rows: Vec<String>) {
        self.mode = Mode::Windows;
        self.windows = rows;
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    /// Returns from the window list to the interaction view without disturbing
    /// the current answer (list "back" link).
    pub fn show_interaction(&mut self, scope: &str) {
        self.mode = Mode::Interaction;
        self.scope = scope.to_string();
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    /// Current cursor position in panel-client coordinates.
    pub fn client_cursor(&self) -> (i32, i32) {
        unsafe {
            let mut point = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut point) == 0 {
                return (-1, -1);
            }
            if ScreenToClient(self.hwnd as _, &mut point) == 0 {
                return (-1, -1);
            }
            (point.x, point.y)
        }
    }

    pub fn click(&self, x: i32, y: i32) -> Click {
        if point_in(&close_rect(), x, y) {
            return Click::Close;
        }
        match self.mode {
            Mode::Windows => {
                if y < 40 {
                    return Click::Back;
                }
                for (index, _) in self.windows.iter().enumerate().take(LIST_ROWS) {
                    if point_in(&list_row_rect(index), x, y) {
                        return Click::WindowRow(index);
                    }
                }
                Click::None
            }
            Mode::Interaction => {
                if y < 10 + HEADER_H {
                    return Click::Header;
                }
                if self.captured {
                    if point_in(&windows_button_rect(), x, y) {
                        return Click::WindowList;
                    }
                    if point_in(&region_button_rect(), x, y) {
                        return Click::Region;
                    }
                    // Quick buttons show only while no answer is on screen.
                    if self.result.is_empty() && self.status.is_empty() {
                        for index in 0..QUICK_LABELS.len() {
                            if point_in(&quick_rect(index), x, y) {
                                return Click::Quick(index);
                            }
                        }
                    }
                    if !self.result.is_empty() && point_in(&copy_button_rect(), x, y) {
                        return Click::Copy;
                    }
                    if point_in(&send_button_rect(), x, y) {
                        return Click::Send;
                    }
                }
                Click::None
            }
        }
    }

    pub fn read_question(&self) -> String {
        if self.edit_hwnd == 0 {
            return String::new();
        }
        read_edit_text(self.edit_hwnd)
    }

    pub fn clear_question(&self) {
        if self.edit_hwnd != 0 {
            unsafe { set_window_text(self.edit_hwnd, &[]) };
        }
    }

    pub fn focus_edit(&self) {
        if self.edit_hwnd != 0 {
            unsafe { SetFocus(self.edit_hwnd as _) };
        }
    }

    pub fn repaint(&self) {
        unsafe { paint(self) };
    }
}

// Rect used for the thumbnail display area.
fn thumb_area() -> RECT {
    thumbnail_rect()
}unsafe fn paint(panel: &Panel) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(panel.hwnd as _, &mut ps);
    if hdc.is_null() {
        return;
    }
    let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetClientRect(panel.hwnd as _, &mut client);
    let background = CreateSolidBrush(rgb(24, 26, 32));
    FillRect(hdc, &client, background);
    DeleteObject(background as _);

    let font = create_panel_font(-15, 500);
    let small_font = create_panel_font(-13, 400);
    let previous_font = SelectObject(hdc, font as _);
    SetBkMode(hdc, 1); // TRANSPARENT

    if panel.mode == Mode::Windows {
        paint_windows_list(panel, hdc, font, small_font);
        SelectObject(hdc, previous_font);
        if font != GetStockObject(DEFAULT_GUI_FONT) as HFONT {
            DeleteObject(font as _);
        }
        if small_font != GetStockObject(DEFAULT_GUI_FONT) as HFONT {
            DeleteObject(small_font as _);
        }
        EndPaint(panel.hwnd as _, &ps);
        return;
    }

    // Header: title + status, close glyph on the right.
    SetTextColor(hdc, rgb(122, 178, 255));
    let mut header = RECT { left: MARGIN, top: 10, right: PANEL_WIDTH - MARGIN - 30, bottom: 10 + HEADER_H };
    let label: Vec<u16> = "AI 屏幕感知".encode_utf16().collect();
    DrawTextW(hdc, label.as_ptr(), label.len() as i32, &mut header, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    SelectObject(hdc, small_font as _);
    SetTextColor(hdc, if panel.error.is_empty() { rgb(150, 150, 160) } else { rgb(230, 130, 120) });
    let status_text = if !panel.error.is_empty() { "出错了".to_string() } else { panel.status.clone() };
    if !status_text.is_empty() {
        let mut status_rect = RECT { left: PANEL_WIDTH - MARGIN - 150, top: 10, right: PANEL_WIDTH - MARGIN - 30, bottom: 10 + HEADER_H };
        let wide: Vec<u16> = status_text.encode_utf16().collect();
        DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut status_rect, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
    // Close glyph.
    SetTextColor(hdc, rgb(180, 180, 190));
    let mut close_area = close_rect();
    let close_label: Vec<u16> = "✕".encode_utf16().collect();
    DrawTextW(hdc, close_label.as_ptr(), close_label.len() as i32, &mut close_area, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);

    // Scope label + capture thumbnail.
    SelectObject(hdc, small_font as _);
    SetTextColor(hdc, rgb(160, 160, 170));
    let mut scope_area = scope_rect();
    let scope: Vec<u16> = panel.scope.encode_utf16().collect();
    DrawTextW(hdc, scope.as_ptr(), scope.len() as i32, &mut scope_area, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    let thumb = thumb_area();
    if let Some((rgba, width, height)) = &panel.thumbnail {
        draw_thumbnail(hdc, rgba, *width, *height, &thumb);
    } else {
        let placeholder = CreateSolidBrush(rgb(34, 37, 44));
        FillRect(hdc, &thumb, placeholder);
        DeleteObject(placeholder as _);
    }

    if panel.captured {
        // Context buttons: pick a single window, or select a region instead.
        draw_button(hdc, small_font, &windows_button_rect(), "选窗口", false);
        draw_button(hdc, small_font, &region_button_rect(), "框选区域", false);
        // Quick questions (only while no answer is on screen).
        if panel.result.is_empty() && panel.status.is_empty() {
            for (index, label) in QUICK_LABELS.iter().enumerate() {
                draw_button(hdc, small_font, &quick_rect(index), label, false);
            }
        }
    }

    // Result text: word wrapped, bottom-anchored when it overflows.
    let mut area = result_rect();
    let shown = tail_for_paint(&panel.result, 4000);
    let text: Vec<u16> = shown.encode_utf16().collect();
    SelectObject(hdc, font as _);
    SetTextColor(hdc, rgb(232, 232, 240));
    if !text.is_empty() {
        let mut measure = area;
        DrawTextW(hdc, text.as_ptr(), text.len() as i32, &mut measure, DT_CALCRECT | DT_WORDBREAK);
        if measure.bottom > area.bottom {
            area.top = area.bottom - (area.bottom - area.top).min(measure.bottom - measure.top);
        }
        let mut draw = area;
        DrawTextW(hdc, text.as_ptr(), text.len() as i32, &mut draw, DT_WORDBREAK);
    } else if panel.error.is_empty() && panel.status.is_empty() && panel.captured {
        SetTextColor(hdc, rgb(120, 120, 130));
        let mut hint = area;
        let hint_text: Vec<u16> = "回答会显示在这里。".encode_utf16().collect();
        DrawTextW(hdc, hint_text.as_ptr(), hint_text.len() as i32, &mut hint, DT_WORDBREAK);
    }
    if !panel.error.is_empty() {
        SetTextColor(hdc, rgb(230, 130, 120));
        let mut error_rect = result_rect();
        let error_text: Vec<u16> = panel.error.encode_utf16().collect();
        DrawTextW(hdc, error_text.as_ptr(), error_text.len() as i32, &mut error_rect, DT_WORDBREAK);
    }

    if panel.captured {
        // Copy answer (visible with an answer) + question input row.
        if !panel.result.is_empty() {
            draw_button(hdc, small_font, &copy_button_rect(), "复制回答", false);
        }
        // Send button (the Edit control paints itself).
        let send = send_button_rect();
        let send_fill = CreateSolidBrush(rgb(122, 178, 255));
        FillRect(hdc, &send, send_fill);
        DeleteObject(send_fill as _);
        SetTextColor(hdc, rgb(20, 24, 32));
        let send_label: Vec<u16> = "发送".encode_utf16().collect();
        let mut send_text = send;
        DrawTextW(hdc, send_label.as_ptr(), send_label.len() as i32, &mut send_text, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }

    // Note line (degradations, hints, errors).
    if !panel.note.is_empty() {
        SelectObject(hdc, small_font as _);
        SetTextColor(hdc, rgb(150, 150, 160));
        let mut note_area = note_rect();
        let note: Vec<u16> = panel.note.encode_utf16().collect();
        DrawTextW(hdc, note.as_ptr(), note.len() as i32, &mut note_area, DT_WORDBREAK);
    }

    SelectObject(hdc, previous_font);
    if font != GetStockObject(DEFAULT_GUI_FONT) as HFONT {
        DeleteObject(font as _);
    }
    if small_font != GetStockObject(DEFAULT_GUI_FONT) as HFONT {
        DeleteObject(small_font as _);
    }
    EndPaint(panel.hwnd as _, &ps);
}

unsafe fn paint_windows_list(panel: &Panel, hdc: HDC, font: HFONT, small_font: HFONT) {
    // Header: back link + title, close glyph on the right.
    SelectObject(hdc, small_font as _);
    SetTextColor(hdc, rgb(122, 178, 255));
    let mut back = RECT { left: MARGIN, top: 10, right: MARGIN + 44, bottom: 10 + HEADER_H };
    let back_label: Vec<u16> = "‹ 返回".encode_utf16().collect();
    DrawTextW(hdc, back_label.as_ptr(), back_label.len() as i32, &mut back, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    let mut header = RECT { left: MARGIN + 52, top: 10, right: PANEL_WIDTH - MARGIN - 30, bottom: 10 + HEADER_H };
    let label: Vec<u16> = "选择要读取的窗口".encode_utf16().collect();
    DrawTextW(hdc, label.as_ptr(), label.len() as i32, &mut header, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    SetTextColor(hdc, rgb(180, 180, 190));
    let mut close_area = close_rect();
    let close_label: Vec<u16> = "✕".encode_utf16().collect();
    DrawTextW(hdc, close_label.as_ptr(), close_label.len() as i32, &mut close_area, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);

    SelectObject(hdc, font as _);
    if panel.windows.is_empty() {
        SetTextColor(hdc, rgb(150, 150, 160));
        let mut empty = RECT { left: MARGIN, top: 60, right: PANEL_WIDTH - MARGIN, bottom: 100 };
        let empty_label: Vec<u16> = "未找到可读取的窗口。".encode_utf16().collect();
        DrawTextW(hdc, empty_label.as_ptr(), empty_label.len() as i32, &mut empty, DT_SINGLELINE | DT_VCENTER);
    }
    for (index, row) in panel.windows.iter().enumerate().take(LIST_ROWS) {
        let area = list_row_rect(index);
        let hover_fill = CreateSolidBrush(rgb(38, 42, 52));
        FillRect(hdc, &area, hover_fill);
        DeleteObject(hover_fill as _);
        SetTextColor(hdc, rgb(225, 225, 235));
        let wide: Vec<u16> = row.encode_utf16().collect();
        let mut text_rect = RECT { left: area.left + 8, top: area.top, right: area.right - 8, bottom: area.bottom };
        DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut text_rect, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
    if panel.windows.len() > LIST_ROWS {
        SelectObject(hdc, small_font as _);
        SetTextColor(hdc, rgb(150, 150, 160));
        let mut note = RECT { left: MARGIN, top: 40 + (LIST_ROWS as i32) * ROW_H + 6, right: PANEL_WIDTH - MARGIN, bottom: PANEL_HEIGHT - 20 };
        let note_label: Vec<u16> = format!("仅列出前 {} 个窗口。", LIST_ROWS).encode_utf16().collect();
        DrawTextW(hdc, note_label.as_ptr(), note_label.len() as i32, &mut note, DT_SINGLELINE);
    }
}

/// Draws a bordered button with centered text (ghost style).
unsafe fn draw_button(hdc: HDC, font: HFONT, rect: &RECT, label: &str, primary: bool) {
    let fill = CreateSolidBrush(if primary { rgb(52, 90, 150) } else { rgb(52, 56, 66) });
    FillRect(hdc, rect, fill);
    DeleteObject(fill as _);
    SelectObject(hdc, font);
    SetTextColor(hdc, if primary { rgb(235, 240, 250) } else { rgb(215, 215, 225) });
    let wide: Vec<u16> = label.encode_utf16().collect();
    let mut area = *rect;
    DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut area, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
}

/// Draws an RGBA thumbnail scaled to fit inside `area`, centered.
unsafe fn draw_thumbnail(hdc: HDC, rgba: &[u8], width: u32, height: u32, area: &RECT) {
    use windows_sys::Win32::Graphics::Gdi::{StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY};
    if width == 0 || height == 0 {
        return;
    }
    let area_w = (area.right - area.left) as f64;
    let area_h = (area.bottom - area.top) as f64;
    let scale = (area_w / width as f64).min(area_h / height as f64).min(2.0);
    let draw_w = (width as f64 * scale).max(1.0) as i32;
    let draw_h = (height as f64 * scale).max(1.0) as i32;
    let x = area.left + ((area.right - area.left) - draw_w) / 2;
    let y = area.top + ((area.bottom - area.top) - draw_h) / 2;
    // RGBA → BGRA (top-down via negative biHeight).
    let mut bgra: Vec<u8> = rgba.chunks_exact(4).flat_map(|px| [px[2], px[1], px[0], px[3]]).collect();
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width as i32;
    bmi.bmiHeader.biHeight = -(height as i32);
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = 0; // BI_RGB
    StretchDIBits(
        hdc,
        x, y, draw_w, draw_h,
        0, 0, width as i32, height as i32,
        bgra.as_mut_ptr() as *const std::ffi::c_void,
        &bmi,
        DIB_RGB_COLORS,
        SRCCOPY,
    );
}

/// Bounds the paint cost for long answers: only the tail is rendered, which is
/// also the part the user is reading while the stream appends.
fn tail_for_paint(text: &str, maximum_chars: usize) -> &str {
    let char_count = text.chars().count();
    if char_count <= maximum_chars {
        return text;
    }
    let skip = char_count - maximum_chars;
    let start = text.char_indices().nth(skip).map(|(index, _)| index).unwrap_or(0);
    let tail = &text[start..];
    match tail.find('\n') {
        Some(position) => &tail[position + 1..],
        None => tail,
    }
}

unsafe fn create_panel_font(size: i32, weight: i32) -> HFONT {
    let face: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
    let font = CreateFontW(size, 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
    if font.is_null() {
        GetStockObject(DEFAULT_GUI_FONT) as HFONT
    } else {
        font
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_test_rects_stay_inside_the_panel() {
        let rects = [
            scope_rect(),
            thumbnail_rect(),
            close_rect(),
            windows_button_rect(),
            region_button_rect(),
            quick_rect(0),
            quick_rect(1),
            quick_rect(2),
            result_rect(),
            copy_button_rect(),
            send_button_rect(),
            edit_rect(),
            note_rect(),
        ];
        for rect in &rects {
            assert!(rect.left >= 0 && rect.top >= 0);
            assert!(rect.right <= PANEL_WIDTH && rect.bottom <= PANEL_HEIGHT);
            assert!(rect.right > rect.left && rect.bottom > rect.top);
        }
        // Rows never overlap the footer controls.
        assert!(result_rect().bottom < copy_button_rect().top);
        assert!(copy_button_rect().bottom < edit_rect().top);
        assert!(note_rect().top > send_button_rect().bottom);
    }

    #[test]
    fn quick_buttons_do_not_overlap_each_other() {
        for index in 0..QUICK_LABELS.len() - 1 {
            let a = quick_rect(index);
            let b = quick_rect(index + 1);
            assert!(a.right <= b.left);
        }
        assert!(quick_rect(2).right < PANEL_WIDTH);
    }

    #[test]
    fn list_rows_fill_the_panel_without_collisions() {
        let last = list_row_rect(LIST_ROWS - 1);
        assert!(last.bottom <= PANEL_HEIGHT - 20, "the cap note stays visible");
        for index in 0..LIST_ROWS - 1 {
            assert!(list_row_rect(index).bottom <= list_row_rect(index + 1).top);
        }
    }

    #[test]
    fn paint_tail_keeps_the_last_page_of_long_answers() {
        let long = "段落\n".repeat(3000);
        let tail = tail_for_paint(&long, 100);
        assert!(tail.chars().count() <= 101);
        assert_eq!(tail_for_paint("短回答", 100), "短回答");
    }
}
