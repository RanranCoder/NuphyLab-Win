// Text insertion (Windows port of VoiceInsertion.swift, simplified per the
// 1.2.49 behaviour): copy the refined text to the clipboard, send Ctrl+V to
// the foreground window, and keep the clipboard copy as the fallback result
// when the paste could not be dispatched. The Mac AX-level target verification
// has no Windows equivalent; the UI reports the dispatch result instead.
use crate::pocket::clipboard::{send_copy_paste, write_clipboard, WritePayload};

pub enum InsertResult {
    /// The paste keystroke was dispatched; the user confirms the editor.
    Dispatched,
    /// Only the clipboard copy succeeded; the text stays available for Ctrl+V.
    Copied,
}

impl InsertResult {
    pub fn message(&self) -> &'static str {
        match self {
            InsertResult::Dispatched => "已发出粘贴，请检查输入框",
            InsertResult::Copied => "已复制到剪贴板；在输入框按 Ctrl+V 即可粘贴。",
        }
    }
}

/// The paste path restores the previous clipboard after verification on macOS.
/// Windows dispatches immediately, so leaving the text on the clipboard is the
/// documented fallback (the UI surfaces it as the copied state).
pub fn insert(text: &str) -> InsertResult {
    if write_clipboard(&WritePayload::Text { text: text.to_string() }, true).is_err() {
        return InsertResult::Copied;
    }
    if send_copy_paste(true) {
        InsertResult::Dispatched
    } else {
        InsertResult::Copied
    }
}
