// Desktop shelf floating panel (simplified ShelfPanel.swift): a topmost
// never-activating window drawn with plain GDI listing the active shelf's
// items. Selection lives on the panel (click / ctrl-toggle / shift-range);
// actions route to the shelf worker as PanelCommand ops. Unlike the pocket
// panel this window participates in normal mouse input, so the tao event
// loop forwards MouseInput/MouseWheel/KeyboardInput for it (Esc closes).

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tao::dpi::PhysicalSize;
use tao::event_loop::EventLoop;
use tao::window::{Window, WindowBuilder};
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, FillRect, SelectObject, SetBkMode, SetTextColor,
    DT_CENTER, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, HFONT, HDC, PAINTSTRUCT,
};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, SetWindowLongPtrW, GWL_EXSTYLE, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST};

use std::collections::HashSet;

/// COLORREF helper (windows-sys 0.59 has no RGB macro): 0x00BBGGRR.
fn rgb(r: u32, g: u32, b: u32) -> u32 {
    (r & 0xFF) | ((g & 0xFF) << 8) | ((b & 0xFF) << 16)
}

const WIDTH: i32 = 520;
const HEIGHT: i32 = 440;
const MARGIN: i32 = 10;
const HEADER: i32 = 28;
const ROW_HEIGHT: i32 = 26;
const BUTTON_BAR: i32 = 42;
const BUTTON_WIDTH: i32 = 72;
const BUTTON_GAP: i32 = 6;

/// One row the worker pushes to the panel (read-only copy of a shelf item).
#[derive(Clone, Debug)]
pub struct PanelItem {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub bytes: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PanelHit {
    Item(String),
    Button(&'static str),
    None,
}

pub struct Panel {
    pub window: Window,
    hwnd: isize,
    items: Vec<PanelItem>,
    selected: HashSet<String>,
    anchor: Option<String>,
    scroll: i32,
    notice: String,
    shelf_name: String,
    font: HFONT,
}

const BUTTONS: [(&str, &str, &str); 7] = [
    ("open", "打开", "Open"),
    ("copy", "复制", "Copy"),
    ("save", "另存为", "Save"),
    ("batch", "处理", "Process"),
    ("ai", "问AI", "Ask AI"),
    ("remove", "删除", "Remove"),
    ("clear", "清空", "Clear"),
];

impl Panel {
    pub fn create(event_loop: &EventLoop<crate::UserEvent>) -> Panel {
        let window = WindowBuilder::new()
            .with_title("NuPhyLab Shelf")
            .with_visible(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_inner_size(PhysicalSize::new(WIDTH as u32, HEIGHT as u32))
            .build(event_loop)
            .expect("shelf panel window");
        let hwnd = match window.window_handle().ok().map(|h| h.as_raw()) {
            Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        if hwnd != 0 {
            unsafe {
                SetWindowLongPtrW(hwnd as _, GWL_EXSTYLE, (WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW) as isize);
            }
        }
        let face: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
        let font = unsafe { CreateFontW(-14, 0, 0, 0, 400, 0, 0, 0, 0, 0, 0, 0, 0, face.as_ptr()) };
        Panel { window, hwnd, items: Vec::new(), selected: HashSet::new(), anchor: None, scroll: 0, notice: String::new(), shelf_name: String::new(), font }
    }

    /// Shows the panel top-center of the primary work area (placement
    /// choices degrade to top-center on Windows; noted in the settings page).
    pub fn show(&self) {
        if let Some(area) = crate::win::primary_work_area() {
            let x = area.left + ((area.right - area.left) - WIDTH) / 2;
            let y = area.top + 48;
            unsafe {
                SetWindowPos(self.hwnd as _, HWND_TOPMOST, x.max(area.left), y.max(area.top), WIDTH, HEIGHT, SWP_NOACTIVATE);
            }
        }
        unsafe { ShowWindow(self.hwnd as _, SW_SHOWNOACTIVATE) };
        self.window.request_redraw();
    }

    pub fn hide(&self) {
        unsafe { ShowWindow(self.hwnd as _, SW_HIDE) };
    }

    pub fn visible(&self) -> bool {
        self.window.is_visible()
    }

    /// Replaces the displayed rows (worker push).
    pub fn update(&mut self, shelf_name: String, items: Vec<PanelItem>, notice: String) {
        self.shelf_name = shelf_name;
        let live: HashSet<String> = items.iter().map(|item| item.id.clone()).collect();
        self.selected.retain(|id| live.contains(id));
        self.items = items;
        self.notice = notice;
        self.window.request_redraw();
    }

    pub fn selected_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.selected.iter().cloned().collect();
        ids.sort();
        ids
    }

    /// Current selection count for worker-side guardrails.
    pub fn selection_count(&self) -> usize {
        self.selected.len()
    }

    fn rows_area(&self) -> RECT {
        RECT { left: MARGIN, top: MARGIN + HEADER, right: WIDTH - MARGIN, bottom: HEIGHT - MARGIN - BUTTON_BAR }
    }

    fn row_at(&self, x: i32, y: i32) -> Option<String> {
        let area = self.rows_area();
        if x < area.left || x > area.right || y < area.top || y >= area.bottom {
            return None;
        }
        let index = (y - area.top) / ROW_HEIGHT - self.scroll;
        self.items.get(index.max(0) as usize).map(|item| item.id.clone())
    }

    fn button_at(&self, x: i32, y: i32) -> Option<&'static str> {
        let (index, inside) = button_hit(x, y);
        if inside {
            BUTTONS.get(index).map(|(id, _, _)| *id)
        } else {
            None
        }
    }

    /// Click routing: buttons win, then item rows (selection logic).
    /// Ctrl/Shift come from GetAsyncKeyState (tao MouseInput carries none).
    pub fn click(&mut self, x: i32, y: i32) -> PanelHit {
        let ctrl = unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x11) as u16 & 0x8000 != 0 };
        let shift = unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x10) as u16 & 0x8000 != 0 };
        if let Some(button) = self.button_at(x, y) {
            return PanelHit::Button(button);
        }
        if let Some(id) = self.row_at(x, y) {
            if ctrl {
                if !self.selected.remove(&id) {
                    self.selected.insert(id.clone());
                }
                self.anchor = Some(id);
            } else if shift {
                let anchor = self.anchor.clone().or_else(|| self.items.first().map(|item| item.id.clone()));
                if let (Some(anchor), Some(start)) = (anchor, self.items.iter().position(|item| item.id == id)) {
                    let end = self
                        .items
                        .iter()
                        .position(|item| item.id == anchor)
                        .unwrap_or(start);
                    let (from, to) = (start.min(end), start.max(end));
                    self.selected = self.items[from..=to].iter().map(|item| item.id.clone()).collect();
                }
            } else {
                self.selected.clear();
                self.selected.insert(id.clone());
                self.anchor = Some(id);
            }
            self.window.request_redraw();
            return PanelHit::None;
        }
        PanelHit::None
    }

    /// Double click opens the row (routed through the worker for path access).
    pub fn double_click(&mut self, x: i32, y: i32) -> Option<String> {
        self.row_at(x, y)
    }

    /// Current cursor position converted to panel client coordinates.
    pub fn client_cursor(&self) -> (i32, i32) {
        unsafe {
            use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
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

    pub fn wheel(&mut self, delta: i32) {
        let rows = self.items.len() as i32;
        let visible = (self.rows_area().bottom - self.rows_area().top) / ROW_HEIGHT;
        let maximum = (rows - visible).max(0);
        self.scroll = (self.scroll - delta / 120).clamp(0, maximum);
        self.window.request_redraw();
    }

    /// Requests a repaint (worker-side state changed).
    pub fn repaint(&self) {
        self.window.request_redraw();
    }

    /// Full GDI paint; called from the main loop's RedrawRequested.
    pub fn draw(&self) {
        if self.hwnd == 0 {
            return;
        }
        unsafe { paint(self.hwnd, self) };
    }
}

fn button_hit(x: i32, y: i32) -> (usize, bool) {
    let top = HEIGHT - MARGIN - BUTTON_BAR + 4;
    if y < top || y > top + BUTTON_BAR - 8 {
        return (0, false);
    }
    for (index, _) in BUTTONS.iter().enumerate() {
        let left = MARGIN + (BUTTON_WIDTH + BUTTON_GAP) * index as i32;
        if x >= left && x <= left + BUTTON_WIDTH {
            return (index, true);
        }
    }
    (0, false)
}

fn kind_letter(kind: &str) -> &'static str {
    match kind {
        "folder" => "D",
        "image" => "I",
        "text" => "T",
        "rich" => "R",
        "link" => "L",
        _ => "F",
    }
}

fn format_bytes(bytes: i64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

unsafe fn paint(hwnd: isize, panel: &Panel) {
    let mut paint: PAINTSTRUCT = std::mem::zeroed();
    let hdc: HDC = BeginPaint(hwnd as _, &mut paint);
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd as _, &mut client);
    let background = CreateSolidBrush(rgb(24, 26, 32));
    FillRect(hdc, &client, background);
    DeleteObject(background);
    let old_font = SelectObject(hdc, panel.font as *mut core::ffi::c_void);

    // Header: shelf name + count.
    let mut header_rect = RECT { left: MARGIN, top: MARGIN, right: WIDTH - MARGIN, bottom: MARGIN + HEADER };
    let header = if panel.shelf_name.is_empty() { "暂存台".to_string() } else { panel.shelf_name.clone() };
    let title: Vec<u16> = format!("{header} · {}\0", panel.items.len()).encode_utf16().collect();
    SetBkMode(hdc, 1);
    SetTextColor(hdc, rgb(230, 232, 240));
    DrawTextW(hdc, title.as_ptr(), (title.len() as i32) - 1, &mut header_rect, DT_SINGLELINE | DT_VCENTER);

    // Rows.
    let mut area = panel.rows_area();
    let mut row_rect = RECT { left: area.left, right: area.right, top: 0, bottom: 0 };
    for (index, item) in panel.items.iter().enumerate() {
        let top = area.top + (index as i32 + panel.scroll) * ROW_HEIGHT;
        if top > area.bottom || top + ROW_HEIGHT < area.top {
            continue;
        }
        row_rect.top = top;
        row_rect.bottom = top + ROW_HEIGHT;
        let selected = panel.selected.contains(&item.id);
        if selected {
            let highlight = CreateSolidBrush(rgb(52, 84, 132));
            FillRect(hdc, &row_rect, highlight);
            DeleteObject(highlight);
        }
        let label: Vec<u16> = format!("[{}] {}  ({})\0", kind_letter(&item.kind), item.title, format_bytes(item.bytes))
            .encode_utf16()
            .collect();
        SetTextColor(hdc, if selected { rgb(255, 255, 255) } else { rgb(200, 204, 216) });
        DrawTextW(hdc, label.as_ptr(), (label.len() as i32) - 1, &mut row_rect, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
    if panel.items.is_empty() {
        SetTextColor(hdc, rgb(140, 146, 160));
        let empty: Vec<u16> = if panel.notice.is_empty() { "暂存台是空的\0".encode_utf16().collect() } else { format!("{}\0", panel.notice).encode_utf16().collect() };
        DrawTextW(hdc, empty.as_ptr(), (empty.len() as i32) - 1, &mut area, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    }

    // Buttons.
    let mut button_rect = RECT { top: 0, bottom: 0, left: 0, right: 0 };
    for (index, (_, zh, en)) in BUTTONS.iter().enumerate() {
        let left = MARGIN + (BUTTON_WIDTH + BUTTON_GAP) * index as i32;
        button_rect.left = left;
        button_rect.right = left + BUTTON_WIDTH;
        button_rect.top = HEIGHT - MARGIN - BUTTON_BAR + 4;
        button_rect.bottom = HEIGHT - MARGIN - 4;
        let label: Vec<u16> = format!("{zh}\0").encode_utf16().collect();
        SetTextColor(hdc, rgb(210, 214, 226));
        DrawTextW(hdc, label.as_ptr(), (label.len() as i32) - 1, &mut button_rect, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
        let _ = en;
    }

    SelectObject(hdc, old_font);
    EndPaint(hwnd as _, &paint);
}
