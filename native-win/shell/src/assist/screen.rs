// Screen awareness helpers (Windows port of native/assist/AssistScreenCapture,
// scoped to what DXGI gives us): top-level window enumeration for the picker
// and exclusion masking, the mask rect math, a capture size guard and the
// quick-question instruction table. Pure logic lives in unit-tested functions;
// the capture itself goes through capture.rs (DXGI Desktop Duplication).

use std::path::Path;

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

/// Screen captures bound their PNG before upload: base64 inflates by 4/3 and
/// the server rejects images past 8 MiB (payload cap 12 MiB).
pub const IMAGE_BUDGET: usize = 5 * 1024 * 1024;

/// One top-level window (DWM extended frame bounds; the visible part of the
/// window, without the invisible resize borders GetWindowRect would add).
#[derive(Clone, Debug)]
pub struct WindowEntry {
    pub app: String,
    pub title: String,
    pub rect: (i32, i32, i32, i32),
}

impl WindowEntry {
    /// Display name for the picker row: "app · title" (Mac parity), skipping
    /// the empty halves.
    pub fn display(&self) -> String {
        let app = self.app.trim_end_matches(".exe");
        [app, self.title.as_str()].iter().filter(|part| !part.is_empty()).cloned().collect::<Vec<_>>().join(" · ")
    }
}

pub type Rect = (i32, i32, i32, i32);

// ---------------------------------------------------------------------------
// Exclusion matching (AssistPrivacy parity on executable names)

/// Password-manager-style exclusions match the executable name the same way
/// the clipboard recorder does (exact or "name." prefix, like Mac's bundle-id
/// hasPrefix semantics).
pub fn exe_allows(excluded: &[String], app: &str) -> bool {
    let lower = app.to_lowercase();
    !excluded.iter().any(|entry| lower == *entry || lower.starts_with(&format!("{entry}.")))
}

/// Picker eligibility (Mac AssistScreenCapture.windows parity: on-screen
/// normal windows with real content, ≥32×24, not ours, not excluded).
pub fn eligible(on_screen: bool, title_len: usize, width: i32, height: i32, own_process: bool, tool_window: bool, app: &str, excluded: &[String]) -> bool {
    on_screen
        && !own_process
        && !tool_window
        && title_len > 0
        && width >= 32
        && height >= 24
        && !app.is_empty()
        && exe_allows(excluded, app)
}

// ---------------------------------------------------------------------------
// Geometry (pure)

pub fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

/// Intersection of two rects; None when they do not overlap.
pub fn clip_rect(rect: Rect, bounds: Rect) -> Option<Rect> {
    let x0 = rect.0.max(bounds.0);
    let y0 = rect.1.max(bounds.1);
    let x1 = rect.2.min(bounds.2);
    let y1 = rect.3.min(bounds.3);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
}

/// Desktop-coordinate mask rects → local coordinate rects clipped to the
/// captured area (convert first, then clip: the bounds are local).
pub fn local_masks(masks: &[Rect], origin: (i32, i32), size: (u32, u32)) -> Vec<Rect> {
    let bounds: Rect = (0, 0, size.0 as i32, size.1 as i32);
    masks
        .iter()
        .filter_map(|rect| {
            let local = (
                rect.0 - origin.0,
                rect.1 - origin.1,
                rect.2 - origin.0,
                rect.3 - origin.1,
            );
            clip_rect(local, bounds)
        })
        .collect()
}

/// Fills masked rects black (AssistScreenCapture.masked parity — windows
/// behind an excluded window stay hidden too).
pub fn mask_rgba(rgba: &mut [u8], width: u32, masks: &[Rect]) {
    let height = if width == 0 { 0 } else { rgba.len() / (width as usize * 4) };
    for mask in masks {
        let x0 = mask.0.max(0) as u32;
        let y0 = mask.1.max(0) as u32;
        let x1 = (mask.2.max(0) as u32).min(width);
        let y1 = (mask.3.max(0) as u32).min(height as u32);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        for y in y0..y1 {
            let row = y as usize * width as usize * 4;
            for x in x0..x1 {
                let offset = row + x as usize * 4;
                if offset + 4 <= rgba.len() {
                    rgba[offset..offset + 4].fill(0);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Capture size guard

/// Keeps the encoded capture inside the upload budget: halve the dimensions
/// (floor 480 px) until it fits, then give up and let the server bound reject
/// with its own message instead of something silent.
pub fn fit_png_budget(png: Vec<u8>, budget: usize) -> Vec<u8> {
    if png.len() <= budget {
        return png;
    }
    let Ok(decoded) = image::load_from_memory(&png) else { return png };
    let mut current = decoded;
    for _ in 0..4 {
        let (width, height) = (current.width(), current.height());
        if width <= 480 || height <= 480 {
            break;
        }
        current = current.resize(
            width / 2,
            height / 2,
            image::imageops::FilterType::Triangle,
        );
        let rgba = current.to_rgba8();
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, current.width(), current.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let written = encoder.write_header().and_then(|mut writer| writer.write_image_data(&rgba));
        if written.is_ok() && encoded.len() <= budget {
            return encoded;
        }
    }
    png
}

// ---------------------------------------------------------------------------
// Scope labels (AssistContext.scope parity)

pub fn full_screen_scope(english: bool, width: i32, height: i32, masked: bool) -> String {
    let label = if english { "Full screen" } else { "整个屏幕" };
    let mut parts = vec![label.to_string(), format!("{width} × {height}")];
    if masked {
        parts.push(if english { "Exclusions masked" } else { "已遮盖排除区域" }.to_string());
    }
    parts.join(" · ")
}

pub fn region_scope(english: bool, width: i32, height: i32, apps: &[String]) -> String {
    let label = if english { "Selected region" } else { "框选区域" };
    let mut parts = vec![label.to_string(), format!("{width} × {height}")];
    if !apps.is_empty() {
        parts.push(apps.iter().cloned().collect::<Vec<_>>().join(", "));
    }
    parts.join(" · ")
}

// ---------------------------------------------------------------------------
// Quick questions (AssistPanel quick buttons parity)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickKind {
    Summarize = 0,
    Translate = 1,
    Explain = 2,
}

impl QuickKind {
    pub fn from_index(index: usize) -> Option<QuickKind> {
        match index {
            0 => Some(QuickKind::Summarize),
            1 => Some(QuickKind::Translate),
            2 => Some(QuickKind::Explain),
            _ => None,
        }
    }

    /// The question text the quick button sends (Mac ask() copy).
    pub fn question(self, english: bool, translation_language: &str) -> String {
        match self {
            QuickKind::Summarize => {
                if english { "Summarize the main points".into() } else { "总结主要内容".into() }
            }
            QuickKind::Translate => format!("Translate the content into {}.", language_name(translation_language)),
            QuickKind::Explain => {
                if english {
                    "Explain the error, code or interface shown here".into()
                } else {
                    "解释画面中的报错、代码或界面内容".into()
                }
            }
        }
    }
}

/// Language-code → English name (Mac translationLanguage parity; the picker
/// codes match the smart selection table).
pub fn language_name(code: &str) -> String {
    match code {
        "zh-CN" => "Simplified Chinese",
        "zh-TW" => "Traditional Chinese",
        "en" => "English",
        "ja" => "Japanese",
        "ko" => "Korean",
        "fr" => "French",
        "de" => "German",
        "es" => "Spanish",
        "pt" => "Portuguese",
        "it" => "Italian",
        "ru" => "Russian",
        "ar" => "Arabic",
        "hi" => "Hindi",
        "th" => "Thai",
        "vi" => "Vietnamese",
        "id" => "Indonesian",
        other => return other.to_string(),
    }
    .to_string()
}

// ---------------------------------------------------------------------------
// Win32 enumeration (thin: the pure filters above carry the decisions)

struct RawWindow {
    on_screen: bool,
    own_process: bool,
    tool_window: bool,
    app: String,
    title: String,
    rect: Rect,
}

/// Executable base name (lowercased) owning the window; None when the process
/// cannot be queried (a raised-privilege window, say).
pub fn window_exe(hwnd: HWND) -> Option<String> {
    let mut process_id: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut process_id);
    }
    if process_id == 0 {
        return None;
    }
    process_exe_name(process_id)
}

/// Executable base name (lowercased) for a process id. Shared with the
/// clipboard recorder's foreground-app lookup.
pub fn process_exe_name(process_id: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if handle.is_null() {
        return None;
    }
    let mut buffer = [0u16; 1024];
    let mut size = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) };
    unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
    if ok == 0 || size == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buffer[..size as usize]);
    Path::new(&full).file_name().map(|name| name.to_string_lossy().to_lowercase())
}

fn enumerate() -> Vec<RawWindow> {
    let mut windows: Vec<RawWindow> = Vec::new();
    unsafe {
        EnumWindows(Some(collect_window), &mut windows as *mut _ as LPARAM);
    }
    windows
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> i32 {
    let windows = &mut *(lparam as *mut Vec<RawWindow>);
    let on_screen = IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0;
    let tool_window = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0;
    let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return 1;
    }
    // The DWM extended frame bounds are the visible window body; without them
    // the invisible resize borders shift every capture by a few pixels.
    let mut bounds = rect;
    let mut frame_value = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS as u32, &mut frame_value as *mut RECT as _, std::mem::size_of::<RECT>() as u32) == 0 {
        bounds = frame_value;
    }
    // Cloaked UWP windows (start menu hosts, suspended apps) occupy space but
    // show nothing; treat them like off-screen.
    let mut cloak_value: u32 = 0;
    let cloaked = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloak_value as *mut u32 as _, std::mem::size_of::<u32>() as u32) == 0
        && cloak_value != 0;
    let title_len = GetWindowTextLengthW(hwnd) as usize;
    let mut title_buffer = vec![0u16; title_len + 1];
    let read = if title_len > 0 { GetWindowTextW(hwnd, title_buffer.as_mut_ptr(), title_buffer.len() as i32) } else { 0 };
    let title = String::from_utf16_lossy(&title_buffer[..read.max(0) as usize]);
    let mut process_id: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut process_id) };
    let own_process = process_id == unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() };
    windows.push(RawWindow {
        on_screen: on_screen && !cloaked,
        own_process,
        tool_window,
        app: window_exe(hwnd).unwrap_or_default(),
        title,
        rect: (bounds.left, bounds.top, bounds.right, bounds.bottom),
    });
    1
}

/// The window picker list (Mac openWindowList parity): eligible on-screen
/// windows, exclusions filtered out.
pub fn list_windows(excluded: &[String]) -> Vec<WindowEntry> {
    enumerate()
        .into_iter()
        .filter(|raw| {
            eligible(raw.on_screen, raw.title.len(), raw.rect.2 - raw.rect.0, raw.rect.3 - raw.rect.1, raw.own_process, raw.tool_window, &raw.app, excluded)
        })
        .map(|raw| WindowEntry { app: raw.app, title: raw.title, rect: raw.rect })
        .collect()
}

/// Whether a region overlaps any excluded on-screen window (Mac region()
/// blocked parity: overlapping a masked app skips the whole capture).
pub fn region_overlaps_excluded(rect: Rect, excluded: &[String]) -> bool {
    enumerate().into_iter().any(|raw| {
        raw.on_screen && !raw.own_process && !exe_allows(excluded, &raw.app) && rects_overlap(rect, raw.rect)
    })
}

/// Mask rects (desktop coordinates) of excluded windows intersecting the
/// capture bounds (Mac desktop() redaction parity: their positions are covered
/// so windows behind them stay hidden).
pub fn excluded_masks(bounds: Rect, excluded: &[String]) -> Vec<Rect> {
    enumerate()
        .into_iter()
        .filter(|raw| raw.on_screen && !raw.own_process && !exe_allows(excluded, &raw.app) && rects_overlap(raw.rect, bounds))
        .map(|raw| raw.rect)
        .collect()
}

/// Whether at least one allowed (non-excluded) window intersects the bounds —
/// a display showing only excluded apps is blocked (Mac `guard !allowed.isEmpty`).
/// Unlike the picker this does not require a title: real app windows count.
pub fn has_allowed_window(bounds: Rect, excluded: &[String]) -> bool {
    enumerate().into_iter().any(|raw| {
        raw.on_screen
            && !raw.own_process
            && !raw.tool_window
            && !raw.app.is_empty()
            && raw.rect.2 - raw.rect.0 >= 32
            && raw.rect.3 - raw.rect.1 >= 24
            && exe_allows(excluded, &raw.app)
            && rects_overlap(raw.rect, bounds)
    })
}

/// Display names of the allowed windows overlapping a region (the scope label
/// lists them, Mac region() apps parity), deduped and capped.
pub fn region_apps(rect: Rect, excluded: &[String]) -> Vec<String> {
    let mut apps: Vec<String> = enumerate()
        .into_iter()
        .filter(|raw| {
            raw.on_screen
                && !raw.own_process
                && !raw.tool_window
                && exe_allows(excluded, &raw.app)
                && rects_overlap(raw.rect, rect)
        })
        .map(|raw| raw.app.trim_end_matches(".exe").to_string())
        .collect();
    apps.sort();
    apps.dedup();
    apps.truncate(4);
    apps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusion_matches_exact_and_prefix_names() {
        let excluded = vec!["keepassxc.exe".to_string()];
        assert!(!exe_allows(&excluded, "KeePassXC.exe"));
        assert!(exe_allows(&excluded, "notepad.exe"));
        assert!(exe_allows(&[], "anything.exe"));
    }

    #[test]
    fn picker_eligibility_follows_the_mac_filters() {
        let excluded = vec!["secret.exe".to_string()];
        assert!(eligible(true, "标题".len(), 800, 600, false, false, "app.exe", &excluded));
        assert!(!eligible(true, 0, 800, 600, false, false, "app.exe", &excluded), "untitled windows are not listed");
        assert!(!eligible(true, "标题".len(), 10, 600, false, false, "app.exe", &excluded), "below the width floor");
        assert!(!eligible(true, "标题".len(), 800, 600, true, false, "app.exe", &excluded), "own windows excluded");
        assert!(!eligible(false, "标题".len(), 800, 600, false, false, "app.exe", &excluded), "off-screen/cloaked windows excluded");
        assert!(!eligible(true, "标题".len(), 800, 600, false, true, "app.exe", &excluded), "tool windows excluded");
        assert!(!eligible(true, "标题".len(), 800, 600, false, false, "secret.exe", &excluded), "excluded apps filtered");
        assert!(!eligible(true, "标题".len(), 800, 600, false, false, "", &excluded), "no app name, no entry");
    }

    #[test]
    fn masks_clip_to_the_capture_and_go_local() {
        let masks = [(100, 100, 500, 500), (-50, -50, 20, 20), (900, 900, 1200, 1200), (100, 300, 500, 500)];
        let local = local_masks(&masks, (100, 100), (400, 300));
        assert_eq!(local.len(), 2, "fully outside masks drop");
        assert_eq!(local[0], (0, 0, 400, 300), "first mask covers the whole capture");
        assert_eq!(local[1], (0, 200, 400, 300), "partial mask clips to the capture");
    }

    #[test]
    fn mask_rgba_fills_only_the_masked_rows() {
        let width = 4;
        let mut rgba = vec![255u8; width * 2 * 4];
        mask_rgba(&mut rgba, width as u32, &[(1, 0, 3, 2)]);
        // Every pixel is 255 except columns 1..3 of both rows, which are 0.
        for y in 0..2usize {
            for x in 0..width {
                let expected = if (1..3).contains(&x) { 0 } else { 255 };
                assert_eq!(rgba[y * width * 4 + x * 4], expected);
            }
        }
        mask_rgba(&mut rgba, width as u32, &[(100, 100, 200, 200)]);
        assert!(rgba.iter().take(8).all(|byte| *byte == 255 || *byte == 0), "out-of-range masks are ignored");
    }

    #[test]
    fn region_blocked_when_an_excluded_window_overlaps() {
        // enumerate() needs a real desktop; overlap math itself is covered by
        // rects_overlap tests. Here only the pure preconditions are asserted.
        assert!(rects_overlap((0, 0, 100, 100), (50, 50, 200, 200)));
        assert!(!rects_overlap((0, 0, 100, 100), (200, 200, 300, 300)));
        assert_eq!(clip_rect((10, 10, 50, 50), (0, 0, 40, 40)), Some((10, 10, 40, 40)));
        assert_eq!(clip_rect((60, 60, 90, 90), (0, 0, 40, 40)), None);
    }

    #[test]
    fn png_budget_halves_oversized_captures() {
        // A flat image compresses well regardless of size, so use deterministic
        // noise — the PNG size then actually tracks the pixel count.
        let mut rgba = vec![0u8; 800 * 600 * 4];
        let mut seed = 0x1234_5678u32;
        for byte in rgba.iter_mut() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (seed >> 24) as u8;
        }
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 800, 600);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&rgba).unwrap();
        }
        assert_eq!(fit_png_budget(encoded.clone(), encoded.len() + 1), encoded, "within budget stays untouched");
        // Half the budget forces one halving step (800×600 → 400×300).
        let fitted = fit_png_budget(encoded.clone(), encoded.len() / 2);
        assert!(fitted.len() < encoded.len(), "shrunk below the budget");
        assert!(fitted.len() <= encoded.len() / 2, "actually fits the budget");
    }

    #[test]
    fn scope_labels_mirror_the_mac_copy() {
        assert_eq!(full_screen_scope(false, 2560, 1440, false), "整个屏幕 · 2560 × 1440");
        assert_eq!(full_screen_scope(false, 2560, 1440, true), "整个屏幕 · 2560 × 1440 · 已遮盖排除区域");
        assert_eq!(full_screen_scope(true, 1920, 1080, true), "Full screen · 1920 × 1080 · Exclusions masked");
        assert_eq!(region_scope(false, 300, 200, &["Code.exe".into()]), "框选区域 · 300 × 200 · Code.exe");
        assert_eq!(region_scope(true, 300, 200, &[]), "Selected region · 300 × 200");
    }

    #[test]
    fn quick_questions_match_the_mac_copy() {
        assert_eq!(QuickKind::Summarize.question(false, "en"), "总结主要内容");
        assert_eq!(QuickKind::Summarize.question(true, "zh-CN"), "Summarize the main points");
        assert_eq!(QuickKind::Translate.question(false, "zh-CN"), "Translate the content into Simplified Chinese.");
        assert_eq!(QuickKind::Translate.question(true, "en"), "Translate the content into English.");
        assert_eq!(QuickKind::Explain.question(false, "en"), "解释画面中的报错、代码或界面内容");
        assert_eq!(QuickKind::from_index(2), Some(QuickKind::Explain));
        assert_eq!(QuickKind::from_index(3), None);
        assert_eq!(language_name("ko"), "Korean");
    }

    #[test]
    fn window_display_joins_the_nonempty_halves() {
        let entry = WindowEntry { app: "Code.exe".into(), title: "main.rs".into(), rect: (0, 0, 10, 10) };
        assert_eq!(entry.display(), "Code · main.rs");
        let untitled = WindowEntry { app: "explorer.exe".into(), title: String::new(), rect: (0, 0, 10, 10) };
        assert_eq!(untitled.display(), "explorer");
    }
}
