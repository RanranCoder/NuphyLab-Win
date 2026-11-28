// Desktop cat window (Mac KeyBuddy panel redesigned for Windows): a
// transparent, click-through, never-activating topmost tao window hosting a
// wry WebView. The page embeds the KICK75 SVG plus a JavaScript motion
// engine (KeyBuddyMotion parity in JS); the shell drives it through
// evaluate_script calls on UserEvent::KeyBuddyKey/KeyBuddyPointer.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tao::dpi::{PhysicalPosition, PhysicalSize};
use tao::event_loop::EventLoop;
use tao::window::{Window, WindowBuilder};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, SW_HIDE, SW_SHOWNOACTIVATE, ShowWindow, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

/// Cat sizes (Mac KeyBuddy.widths parity: 235 / 335 / 465 physical points on
/// a 480×302 canvas).
pub const WIDTHS: [(&str, f64); 3] = [("small", 235.0), ("medium", 335.0), ("large", 465.0)];
pub const POSITIONS: [&str; 4] = ["bottomRight", "bottomLeft", "topRight", "topLeft"];
const CANVAS_WIDTH: f64 = 480.0;
const CANVAS_HEIGHT: f64 = 302.0;
const MARGIN: f64 = 8.0;

pub fn width_for(size: &str) -> f64 {
    WIDTHS.iter().find(|(id, _)| *id == size).map(|(_, width)| *width).unwrap_or(335.0)
}

pub fn valid_position(position: &str) -> bool {
    POSITIONS.contains(&position)
}

const TEMPLATE: &str = include_str!("buddy.html");
const KEYBOARD_SVG: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../shared/key-buddy-kick75.svg"));

fn build_html() -> String {
    // The standalone SVG becomes an inline group: strip the <svg ...> wrapper
    // and keep everything up to </svg>.
    let open_end = KEYBOARD_SVG.find('>').map(|index| index + 1).unwrap_or(0);
    let close_start = KEYBOARD_SVG.rfind("</svg>").unwrap_or(KEYBOARD_SVG.len());
    let keyboard = &KEYBOARD_SVG[open_end..close_start];
    TEMPLATE.replace("{{KEYBOARD_SVG}}", keyboard)
}

pub struct BuddyWindow {
    pub window: Window,
    pub webview: Option<wry::WebView>,
}

impl BuddyWindow {
    pub fn create(event_loop: &EventLoop<crate::UserEvent>) -> BuddyWindow {
        let window = WindowBuilder::new()
            .with_title("NuPhy Lab · Key Buddy")
            .with_visible(false)
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_inner_size(PhysicalSize::new(335u32, (335.0 * CANVAS_HEIGHT / CANVAS_WIDTH) as u32))
            .build(event_loop)
            .expect("key buddy window");
        let hwnd = match window.window_handle().ok().map(|handle| handle.as_raw()) {
            Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        if hwnd != 0 {
            unsafe {
                // Click-through, no taskbar entry, never activates: the cat is
                // pure decoration over whatever is underneath.
                let previous = GetWindowLongPtrW(hwnd as _, GWL_EXSTYLE) as u32;
                SetWindowLongPtrW(
                    hwnd as _,
                    GWL_EXSTYLE,
                    (previous | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST) as isize,
                );
            }
        }
        let webview = wry::WebViewBuilder::new()
            .with_transparent(true)
            .with_html(build_html())
            .build(&window)
            .expect("key buddy webview");
        BuddyWindow { window, webview: Some(webview) }
    }

    /// Positions the window at the chosen corner of the primary work area
    /// (Mac KeyBuddy.place parity: 8px inset, width from the size setting).
    pub fn place(&self, position: &str, size: &str) {
        let Some(area) = crate::win::primary_work_area() else { return };
        let width = width_for(size).min((area.right - area.left) as f64 - 16.0);
        let height = width * CANVAS_HEIGHT / CANVAS_WIDTH;
        let x = if position.ends_with("Left") {
            area.left as f64 + MARGIN
        } else {
            area.right as f64 - width - MARGIN
        };
        let y = if position.starts_with("top") {
            area.top as f64 + MARGIN
        } else {
            area.bottom as f64 - height - MARGIN
        };
        self.window.set_outer_position(PhysicalPosition::new(x as i32, y as i32));
        let _ = self.window.set_inner_size(PhysicalSize::new(width.max(1.0) as u32, height.max(1.0) as u32));
    }

    pub fn show(&self, position: &str, size: &str) {
        self.place(position, size);
        unsafe { ShowWindow(self.hwnd() as _, SW_SHOWNOACTIVATE) };
    }

    pub fn hide(&self) {
        unsafe { ShowWindow(self.hwnd() as _, SW_HIDE) };
    }

    fn hwnd(&self) -> isize {
        match self.window.window_handle().ok().map(|handle| handle.as_raw()) {
            Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        }
    }

    pub fn eval(&self, script: &str) {
        if let Some(webview) = &self.webview {
            let _ = webview.evaluate_script(script);
        }
    }
}
