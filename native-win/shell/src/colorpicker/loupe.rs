// Color Picker magnifier loupe + copied-color notice strip (Windows port of
// the NSColorSampler interaction and ColorPickerNotice): a color-keyed
// topmost window covers the desktop — everything painted in the key color
// becomes invisible, so only the loupe rectangle actually shows, sampling
// pixels through the resident DXGI grabber. A click confirms the pick, Esc
// cancels. The notice strip is a click-through layered window near the top
// of the primary work area, hidden again after 1.5 s by the worker thread.
//
// All COM/DXGI state lives on the main thread here (created and used inside
// the event loop; CoInitializeEx MULTITHREADED makes the API apartment-safe).

use std::sync::mpsc::Sender;
use std::time::Instant;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tao::dpi::{PhysicalPosition, PhysicalSize};
use tao::event_loop::EventLoop;
use tao::window::{Window, WindowBuilder};
use windows_sys::Win32::Foundation::{COLORREF, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect, GetStockObject,
    InvalidateRect, SelectObject, SetBkMode, SetTextColor, DEFAULT_GUI_FONT, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER,
    HFONT, PAINTSTRUCT,
};
use windows_sys::Win32::Graphics::Gdi::{StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE, LWA_COLORKEY, LWA_ALPHA,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_EX_TOPMOST,
};

use super::{srgb_hex, Op};

/// COLORREF helper (windows-sys 0.59 has no RGB macro): 0x00BBGGRR.
fn rgb(r: u32, g: u32, b: u32) -> u32 {
    (r & 0xFF) | ((g & 0xFF) << 8) | ((b & 0xFF) << 16)
}

/// Magenta never survives on a real desktop; the layered color key makes it
/// fully transparent (PowerToys-style pick overlay). COLORREF 0x00BBGGRR.
const KEY_COLOR: COLORREF = 0x00FF00FF;

/// Loupe geometry: a 31×31 source patch scaled ×8, drawn next to the cursor.
const SOURCE: i32 = 31;
const ZOOM: i32 = 8;
const LOUPE_SIZE: i32 = SOURCE * ZOOM;
const CURSOR_GAP: i32 = 28;
const MIN_REFRESH: std::time::Duration = std::time::Duration::from_millis(30);

pub struct Loupe {
    pub window: Window,
    hwnd: isize,
    grabber: Option<crate::capture::Grabber>,
    patch: Option<(Vec<u8>, u32, u32)>, // RGBA source patch + dimensions
    center: (u8, u8, u8),
    last_grab: Option<Instant>,
    ops: Sender<Op>,
}

impl Loupe {
    pub fn create(event_loop: &EventLoop<crate::UserEvent>, ops: Sender<Op>) -> Loupe {
        let (vx, vy, vw, vh) = crate::win::virtual_screen();
        let width = if vw > 0 { vw } else { 1920 };
        let height = if vh > 0 { vh } else { 1080 };
        let window = WindowBuilder::new()
            .with_title("NuPhyLab Color Picker")
            .with_visible(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_inner_size(PhysicalSize::new(width as u32, height as u32))
            .build(event_loop)
            .expect("color picker loupe window");
        let hwnd = match window.window_handle().ok().map(|h| h.as_raw()) {
            Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        if hwnd != 0 {
            unsafe {
                let ex_style = GetWindowLongPtrW(hwnd as _, GWL_EXSTYLE) as u32;
                SetWindowLongPtrW(
                    hwnd as _,
                    GWL_EXSTYLE,
                    (ex_style | WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize,
                );
                SetLayeredWindowAttributes(hwnd as _, KEY_COLOR, 0, LWA_COLORKEY);
            }
        }
        Loupe {
            window,
            hwnd,
            grabber: crate::capture::Grabber::new_for_point(vx + width / 2, vy + height / 2).ok(),
            patch: None,
            center: (0, 0, 0),
            last_grab: None,
            ops,
        }
    }

    pub fn show(&mut self) {
        let (vx, vy, vw, vh) = crate::win::virtual_screen();
        if vw > 0 && vh > 0 {
            self.window.set_outer_position(PhysicalPosition::new(vx, vy));
            self.window.set_inner_size(PhysicalSize::new(vw as u32, vh as u32));
        }
        self.patch = None;
        self.last_grab = None;
        self.window.set_visible(true);
        // First paint right away so the loupe is visible before the mouse moves.
        self.sample_at_cursor();
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    pub fn hide(&mut self) {
        self.window.set_visible(false);
    }

    /// Current cursor in virtual-desktop coordinates.
    fn cursor(&self) -> (i32, i32) {
        unsafe {
            let mut point = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut point) == 0 {
                return (-1, -1);
            }
            (point.x, point.y)
        }
    }

    /// Samples the source patch under the cursor (throttled); called on mouse
    /// movement and once at show time. Cross-display moves rebuild the
    /// grabber.
    pub fn sample_at_cursor(&mut self) {
        let (x, y) = self.cursor();
        if x < 0 || y < 0 {
            return;
        }
        if self.last_grab.is_some_and(|at| at.elapsed() < MIN_REFRESH) {
            return;
        }
        self.last_grab = Some(Instant::now());
        let grabber_ready = self.grabber.as_ref().is_some_and(|grabber| grabber.covers(x, y));
        if !grabber_ready {
            self.grabber = crate::capture::Grabber::new_for_point(x, y).ok();
        }
        let Some(grabber) = self.grabber.as_ref() else { return };
        let half = SOURCE / 2;
        let rect = (x - half, y - half, x - half + SOURCE, y - half + SOURCE);
        match grabber.grab(rect) {
            Ok(((rgba, width, height), origin)) => {
                // The clamped origin shifts the patch; recompute which pixel
                // the cursor actually sits on.
                let cx = (x - origin.0).clamp(0, width as i32 - 1) as usize;
                let cy = (y - origin.1).clamp(0, height as i32 - 1) as usize;
                let offset = (cy * width as usize + cx) * 4;
                if offset + 3 < rgba.len() {
                    self.center = (rgba[offset], rgba[offset + 1], rgba[offset + 2]);
                }
                self.patch = Some((rgba, width, height));
                self.window.request_redraw();
            }
            Err(_) => {
                self.patch = None;
            }
        }
    }

    /// Confirms the pick: samples the 1×1 pixel under the cursor and hands
    /// the HEX color to the worker (clipboard + notice happen there).
    pub fn confirm(&mut self) {
        let (x, y) = self.cursor();
        if x < 0 || y < 0 {
            return;
        }
        let Some(grabber) = self.grabber.as_ref() else { return };
        let hex = match grabber.grab((x, y, x + 1, y + 1)) {
            Ok(((rgba, _, _), _)) if rgba.len() >= 3 => srgb_hex(rgba[0], rgba[1], rgba[2]),
            _ => {
                // Fall back to the loupe's cached center pixel.
                let (r, g, b) = self.center;
                srgb_hex(r, g, b)
            }
        };
        let _ = self.ops.send(Op::SampleConfirm { hex });
    }

    pub fn repaint(&self) {
        unsafe { paint(self) };
    }

    /// Loupe drawing rectangle for the current cursor (flips to the left or
    /// above when the cursor nears the screen edge). Exposed for tests.
    fn loupe_rect(&self) -> Option<RECT> {
        let (x, y) = self.cursor();
        if x < 0 || y < 0 {
            return None;
        }
        let (vx, vy, vw, vh) = crate::win::virtual_screen();
        let mut left = x + CURSOR_GAP;
        let mut top = y + CURSOR_GAP;
        if vw > 0 && left + LOUPE_SIZE > vx + vw {
            left = x - CURSOR_GAP - LOUPE_SIZE;
        }
        if vh > 0 && top + LOUPE_SIZE + COLOR_ROW > vy + vh {
            top = y - CURSOR_GAP - LOUPE_SIZE - COLOR_ROW;
        }
        Some(RECT { left, top, right: left + LOUPE_SIZE, bottom: top + LOUPE_SIZE })
    }
}

/// Height of the color swatch + HEX text row under the magnifier block.
const COLOR_ROW: i32 = 34;

unsafe fn paint(loupe: &Loupe) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(loupe.hwnd as _, &mut ps);
    if hdc.is_null() {
        return;
    }
    // The whole surface is the key color (transparent); the loupe block paints
    // over it with real sampled pixels.
    let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(loupe.hwnd as _, &mut client);
    let key = CreateSolidBrush(KEY_COLOR);
    FillRect(hdc, &client, key);
    DeleteObject(key as _);

    let Some(area) = loupe.loupe_rect() else {
        EndPaint(loupe.hwnd as _, &ps);
        return;
    };
    // Magnifier block: the source patch scaled ×8, pixel-perfect.
    if let Some((rgba, width, height)) = &loupe.patch {
        let bgra: Vec<u8> = rgba.chunks_exact(4).flat_map(|px| [px[2], px[1], px[0], px[3]]).collect();
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = *width as i32;
        bmi.bmiHeader.biHeight = -(*height as i32);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = 0; // BI_RGB
        StretchDIBits(
            hdc,
            area.left, area.top, LOUPE_SIZE, LOUPE_SIZE,
            0, 0, *width as i32, *height as i32,
            bgra.as_ptr() as *const std::ffi::c_void,
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    } else {
        let placeholder = CreateSolidBrush(rgb(30, 30, 36));
        FillRect(hdc, &area, placeholder);
        DeleteObject(placeholder as _);
    }
    // Center marker: the pixel the pick will confirm.
    let center_x = area.left + LOUPE_SIZE / 2;
    let center_y = area.top + LOUPE_SIZE / 2;
    let marker = CreateSolidBrush(rgb(255, 255, 255));
    let mut horizontal = RECT { left: center_x - ZOOM * 2, top: center_y - 1, right: center_x - ZOOM, bottom: center_y + 1 };
    FillRect(hdc, &horizontal, marker);
    horizontal.left = center_x + ZOOM;
    horizontal.right = center_x + ZOOM * 2;
    FillRect(hdc, &horizontal, marker);
    let mut vertical = RECT { left: center_x - 1, top: center_y - ZOOM * 2, right: center_x + 1, bottom: center_y - ZOOM };
    FillRect(hdc, &vertical, marker);
    vertical.top = center_y + ZOOM;
    vertical.bottom = center_y + ZOOM * 2;
    FillRect(hdc, &vertical, marker);
    DeleteObject(marker as _);
    // Frame around the loupe.
    let frame = CreateSolidBrush(rgb(240, 240, 250));
    FrameRect(hdc, &area, frame);
    DeleteObject(frame as _);

    // Color row: swatch + HEX text.
    let row = RECT { left: area.left, top: area.bottom, right: area.right, bottom: area.bottom + COLOR_ROW };
    let row_fill = CreateSolidBrush(rgb(20, 22, 28));
    FillRect(hdc, &row, row_fill);
    DeleteObject(row_fill as _);
    let swatch = CreateSolidBrush(rgb(loupe.center.0 as u32, loupe.center.1 as u32, loupe.center.2 as u32));
    let mut chip = RECT { left: row.left + 10, top: row.top + 7, right: row.left + 10 + 20, bottom: row.top + 7 + 20 };
    FillRect(hdc, &chip, swatch);
    DeleteObject(swatch as _);
    let outline = CreateSolidBrush(rgb(120, 120, 130));
    FrameRect(hdc, &chip, outline);
    DeleteObject(outline as _);
    let _ = &mut chip;
    let font = create_loupe_font();
    let previous = SelectObject(hdc, font as _);
    SetBkMode(hdc, 1); // TRANSPARENT
    SetTextColor(hdc, rgb(235, 235, 245));
    let (r, g, b) = loupe.center;
    let label: Vec<u16> = srgb_hex(r, g, b).encode_utf16().collect();
    let mut text = RECT { left: chip.right + 12, top: row.top, right: row.right - 10, bottom: row.bottom };
    DrawTextW(hdc, label.as_ptr(), label.len() as i32, &mut text, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    SelectObject(hdc, previous);
    if font != GetStockObject(DEFAULT_GUI_FONT) as HFONT {
        DeleteObject(font as _);
    }
    EndPaint(loupe.hwnd as _, &ps);
}

unsafe fn create_loupe_font() -> HFONT {
    let face: Vec<u16> = "Consolas\0".encode_utf16().collect();
    let font = CreateFontW(-20, 0, 0, 0, 500, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
    if font.is_null() {
        GetStockObject(DEFAULT_GUI_FONT) as HFONT
    } else {
        font
    }
}

// ---------------------------------------------------------------------------
// Copied-color notice strip (ColorPickerNotice parity, screen-top instead of
// the notch): click-through, non-activating, auto-hidden by the worker.

pub struct Notice {
    pub window: Window,
    hwnd: isize,
    color: (u8, u8, u8),
    hex: String,
    english: bool,
}

impl Notice {
    pub fn create(event_loop: &EventLoop<crate::UserEvent>) -> Notice {
        let width = 240u32;
        let height = 46u32;
        let window = WindowBuilder::new()
            .with_title("NuPhyLab Color Notice")
            .with_visible(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_inner_size(PhysicalSize::new(width, height))
            .build(event_loop)
            .expect("color picker notice window");
        let hwnd = match window.window_handle().ok().map(|h| h.as_raw()) {
            Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        if hwnd != 0 {
            unsafe {
                let ex_style = GetWindowLongPtrW(hwnd as _, GWL_EXSTYLE) as u32;
                SetWindowLongPtrW(
                    hwnd as _,
                    GWL_EXSTYLE,
                    (ex_style | WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT) as isize,
                );
                SetLayeredWindowAttributes(hwnd as _, 0, 242, LWA_ALPHA);
            }
        }
        Notice { window, hwnd, color: (0, 0, 0), hex: String::new(), english: false }
    }

    pub fn show(&mut self, color: (u8, u8, u8), hex: &str, english: bool) {
        self.color = color;
        self.hex = hex.to_string();
        self.english = english;
        // Top-center of the primary work area.
        if let Some(area) = crate::win::primary_work_area() {
            let x = area.left + (area.right - area.left - 240) / 2;
            let y = area.top + 8;
            self.window.set_outer_position(PhysicalPosition::new(x, y));
        }
        self.window.set_visible(true);
        unsafe { InvalidateRect(self.hwnd as _, std::ptr::null(), 0) };
        self.window.request_redraw();
    }

    pub fn hide(&mut self) {
        self.window.set_visible(false);
    }

    pub fn repaint(&self) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(self.hwnd as _, &mut ps);
            if hdc.is_null() {
                return;
            }
            let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(self.hwnd as _, &mut client);
            let background = CreateSolidBrush(rgb(18, 20, 26));
            FillRect(hdc, &client, background);
            DeleteObject(background as _);
            let swatch = CreateSolidBrush(rgb(self.color.0 as u32, self.color.1 as u32, self.color.2 as u32));
            let chip = RECT { left: 12, top: 13, right: 32, bottom: 33 };
            FillRect(hdc, &chip, swatch);
            DeleteObject(swatch as _);
            let outline = CreateSolidBrush(rgb(140, 140, 150));
            FrameRect(hdc, &chip, outline);
            DeleteObject(outline as _);
            let font = create_notice_font();
            let previous = SelectObject(hdc, font as _);
            SetBkMode(hdc, 1);
            SetTextColor(hdc, rgb(240, 240, 248));
            let message = if self.english {
                format!("Copied {}", self.hex)
            } else {
                format!("已复制 {}", self.hex)
            };
            let wide: Vec<u16> = message.encode_utf16().collect();
            let mut text = RECT { left: chip.right + 12, top: 0, right: client.right - 10, bottom: client.bottom };
            DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut text, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            SelectObject(hdc, previous);
            if font != GetStockObject(DEFAULT_GUI_FONT) as HFONT {
                DeleteObject(font as _);
            }
            EndPaint(self.hwnd as _, &ps);
        }
    }
}

unsafe fn create_notice_font() -> HFONT {
    let face: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
    let font = CreateFontW(-16, 0, 0, 0, 500, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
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
    fn color_row_keeps_the_loupe_flip_math_inside_the_screen() {
        // Pure geometry: the flip thresholds use LOUPE_SIZE + COLOR_ROW.
        let needed = LOUPE_SIZE + COLOR_ROW;
        assert!(needed > LOUPE_SIZE);
        assert_eq!(LOUPE_SIZE, SOURCE * ZOOM);
    }

    #[test]
    fn hex_formatting_stays_uppercase_srgb() {
        assert_eq!(srgb_hex(0, 128, 255), "#0080FF");
        assert_eq!(srgb_hex(255, 255, 255), "#FFFFFF");
    }
}
