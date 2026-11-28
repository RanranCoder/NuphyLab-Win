// Raw Win32 facilities for the shell: job objects, shell/URL launching,
// message boxes and screen metrics. Signatures follow windows-sys (flat
// unsafe functions) so no COM-style generic parameters creep in.
use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, RECT};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MessageBoxW, SystemParametersInfoW, IDYES, MB_DEFBUTTON2,
    MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    MB_YESNO, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SPI_GETWORKAREA, SW_SHOWNORMAL,
};

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Owns a job-object handle. Children assigned to this job are killed by the
/// kernel when the handle closes (including when the shell process dies), so
/// a crashed or force-killed shell can never leave node.exe orphaned.
/// BREAKAWAY_OK lets the in-app updater launch the Inno Setup installer with
/// CREATE_BREAKAWAY_FROM_JOB so it survives the shell's own exit.
pub struct JobObject(HANDLE);

impl JobObject {
    pub fn kill_on_close() -> io::Result<Self> {
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            unsafe { CloseHandle(handle) };
            return Err(io::Error::last_os_error());
        }
        Ok(JobObject(handle))
    }

    pub fn assign(&self, child: &Child) -> io::Result<()> {
        let process = child.as_raw_handle() as HANDLE;
        let ok = unsafe { AssignProcessToJobObject(self.0, process) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Blocks until the process exits and returns its exit code. None if the
/// process handle cannot be opened (already gone and reaped elsewhere).
pub fn wait_process_exit(pid: u32) -> Option<i32> {
    unsafe {
        let process = OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        WaitForSingleObject(process, u32::MAX);
        let mut code: u32 = 0;
        let have_code = GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
        if have_code == 0 {
            None
        } else {
            Some(code as i32)
        }
    }
}

fn shell_execute_raw(file: &[u16], parameters: Option<&[u16]>, directory: Option<&[u16]>) -> bool {
    let empty = wide("");
    let verb = wide("open");
    unsafe {
        let result = ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            parameters.map(|p| p.as_ptr()).unwrap_or(empty.as_ptr()),
            directory.map(|d| d.as_ptr()).unwrap_or(empty.as_ptr()),
            SW_SHOWNORMAL as i32,
        );
        result as isize > 32
    }
}

/// Opens a URL (or any shell verb target) with the default handler.
pub fn shell_open(target: &str) -> bool {
    shell_execute_raw(&wide(target), None, None)
}

/// Opens `url` in a specific browser executable (Chrome / Edge preference for
/// drive.nuphy.io, mirroring the macOS bundle-ID preference).
pub fn open_with_browser(exe_path: &str, url: &str) -> bool {
    shell_execute_raw(&wide(exe_path), Some(&wide(url)), None)
}

pub fn open_settings(deep_link: &str) -> bool {
    shell_execute_raw(&wide(deep_link), None, None)
}

/// Blocking system message box, shown top-most. Runs its own message pump on
/// the calling thread; call from a worker thread when the main loop must keep
/// servicing the webview.
pub fn alert(text: &str, caption: &str, warning: bool) {
    let style = MB_TOPMOST | MB_SETFOREGROUND | MB_OK | if warning { MB_ICONWARNING } else { MB_ICONINFORMATION };
    unsafe {
        MessageBoxW(ptr::null_mut(), wide(text).as_ptr(), wide(caption).as_ptr(), style);
    }
}

/// Yes/No question. Returns true for Yes.
pub fn ask_yes_no(text: &str, caption: &str) -> bool {
    let style = MB_TOPMOST | MB_SETFOREGROUND | MB_YESNO | MB_ICONINFORMATION | MB_DEFBUTTON2;
    let result = unsafe { MessageBoxW(ptr::null_mut(), wide(text).as_ptr(), wide(caption).as_ptr(), style) };
    result == IDYES
}

/// Folder picker (SHBrowseForFolderW; shelf auto-collect source and save-to
/// destination). Returns None when the user cancels.
pub fn browse_folder(title: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{SHBrowseForFolderW, SHGetPathFromIDListW, BROWSEINFOW, BIF_RETURNONLYFSDIRS};
    let mut buffer = [0u16; 260];
    let title_wide = wide(&format!("{title}\0"));
    let mut info: BROWSEINFOW = unsafe { std::mem::zeroed() };
    info.hwndOwner = std::ptr::null_mut();
    info.lpszTitle = title_wide.as_ptr();
    info.ulFlags = BIF_RETURNONLYFSDIRS;
    let pidl = unsafe { SHBrowseForFolderW(&mut info) };
    if pidl.is_null() {
        return None;
    }
    let ok = unsafe { SHGetPathFromIDListW(pidl, buffer.as_mut_ptr()) != 0 };
    unsafe { CoTaskMemFree(pidl as *mut core::ffi::c_void) };
    if !ok {
        return None;
    }
    let end = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    let path = String::from_utf16_lossy(&buffer[..end]);
    (!path.is_empty()).then(|| std::path::PathBuf::from(path))
}

pub fn show_in_explorer(path: &str) {
    let argument = format!("/select,\"{}\"", path.replace('"', ""));
    let _ = shell_execute_raw(&wide("explorer.exe"), Some(&wide(&argument)), None);
}

pub struct WorkArea {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Primary monitor work area (excludes taskbar), in physical pixels.
pub fn primary_work_area() -> Option<WorkArea> {
    unsafe {
        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect as *mut RECT as *mut core::ffi::c_void, 0) == 0 {
            return None;
        }
        Some(WorkArea { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom })
    }
}

/// Union bounding box of all monitors: (left, top, width, height).
pub fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

pub fn downloads_dir() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let dir = std::path::PathBuf::from(home).join("Downloads");
        if dir.is_dir() {
            return dir;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// The known Videos folder for replay MP4s (FOLDERID_Videos via
/// SHGetKnownFolderPath; falls back to %USERPROFILE%\Videos).
pub fn videos_dir() -> std::path::PathBuf {
    known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Videos, "Videos")
}

/// The known Pictures folder for screenshot auto-collection.
pub fn pictures_dir() -> Option<std::path::PathBuf> {
    let dir = known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Pictures, "Pictures");
    (dir != std::path::PathBuf::from(".")) .then_some(dir)
}

/// The known Desktop folder for screenshot auto-collection fallback.
pub fn desktop_dir() -> Option<std::path::PathBuf> {
    let dir = known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Desktop, "Desktop");
    (dir != std::path::PathBuf::from(".")).then_some(dir)
}

/// Ranked user UI languages mapped onto the app's two interface languages.
/// Mac AppHost.systemInterfaceLanguage semantics: walk the user's preferred
/// languages in order, the first "zh" match → "zh-CN", the first "en" match
/// → "en", otherwise "en".
pub fn system_language() -> &'static str {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let mut count: u32 = 0;
    let mut buffer = [0u16; 1024];
    let mut length: u32 = buffer.len() as u32;
    let ok = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer.as_mut_ptr(), &mut length)
    };
    if ok != 0 && count > 0 {
        return map_system_languages(&buffer[..length as usize]).unwrap_or("en");
    }
    "en"
}

/// Pure matcher over a null-separated language-name list ("en-US\0zh-CN\0").
fn map_system_languages(list: &[u16]) -> Option<&'static str> {
    for entry in list.split(|&code| code == 0) {
        if entry.is_empty() {
            continue;
        }
        let end = entry
            .iter()
            .position(|&c| c == '-' as u16 || c == '_' as u16)
            .unwrap_or(entry.len());
        let primary = String::from_utf16_lossy(&entry[..end]).to_ascii_lowercase();
        if primary == "zh" {
            return Some("zh-CN");
        }
        if primary == "en" {
            return Some("en");
        }
    }
    None
}

fn known_folder(folder: &windows_sys::core::GUID, fallback: &str) -> std::path::PathBuf {
    unsafe {
        use windows_sys::core::PWSTR;
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        let mut path: PWSTR = std::ptr::null_mut();
        if windows_sys::Win32::UI::Shell::SHGetKnownFolderPath(folder as *const _ as _, 0, std::ptr::null_mut(), &mut path) == 0
            && !path.is_null()
        {
            let mut length = 0usize;
            while *path.add(length) != 0 {
                length += 1;
            }
            let slice = std::slice::from_raw_parts(path, length);
            let result = String::from_utf16_lossy(slice);
            CoTaskMemFree(path as *mut core::ffi::c_void);
            if !result.is_empty() {
                return std::path::PathBuf::from(result);
            }
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return std::path::PathBuf::from(home).join(fallback);
    }
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_language_mapping() {
        let list: Vec<u16> = "en-US\0zh-CN\0\0".encode_utf16().collect();
        assert_eq!(map_system_languages(&list), Some("en"), "first match wins");
        let list: Vec<u16> = "ja-JP\0zh-Hans-CN\0\0".encode_utf16().collect();
        assert_eq!(map_system_languages(&list), Some("zh-CN"), "primary code ignores script/region");
        let list: Vec<u16> = "fr-FR\0de-DE\0\0".encode_utf16().collect();
        assert_eq!(map_system_languages(&list), None, "no supported language → caller falls back to en");
    }
}
