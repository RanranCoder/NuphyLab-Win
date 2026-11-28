// My Commands bridge (Windows port of the macOS mySelectionCommands WebMessage
// handler): the command library lives server-side (selection-commands.json via
// /api/selection), so this worker forwards library ops over HTTP and composes
// the UI Status. The macOS standalone shortcut (with the AX copy handoff) has
// no Windows equivalent in this milestone — commands run from the smart
// selection panel wheel instead, and the shortcut row reports that honestly.
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::worker::WorkerLog;
use crate::UserEvent;

/// The honest trigger note the settings page shows in place of a shortcut
/// (Windows runs commands from the smart selection panel wheel).
pub const TRIGGER_NOTE: &str =
    "Windows 版通过智能框选触发指令：框选文字后滚轮切换到指令即可运行；独立快捷键即将提供。";
const RECORD_NOTE: &str =
    "Windows 版当前通过智能框选触发指令，暂无可录制的独立快捷键。";
const TRY_NOTE: &str = "试运行完成，结果已复制到剪贴板。";

pub enum Op {
    Ipc { id: i64, values: Value },
    ServerReady { base: String, token: String },
}

#[derive(Clone)]
pub struct MyCommandsHandle {
    sender: Sender<Op>,
}

impl MyCommandsHandle {
    pub fn send(&self, op: Op) {
        let _ = self.sender.send(op);
    }
}

pub fn spawn(log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) -> MyCommandsHandle {
    let (sender, receiver) = channel::<Op>();
    std::thread::Builder::new()
        .name("mycommands-worker".into())
        .spawn(move || worker_loop(receiver, log, proxy))
        .expect("mycommands worker thread");
    MyCommandsHandle { sender }
}

fn worker_loop(receiver: Receiver<Op>, log: Arc<WorkerLog>, proxy: EventLoopProxy<UserEvent>) {
    let mut server: Option<(String, String)> = None;
    while let Ok(op) = receiver.recv() {
        match op {
            Op::ServerReady { base, token } => server = Some((base, token)),
            Op::Ipc { id, values } => {
                let (ok, payload, error) = handle(&mut server, &values, &log);
                let _ = proxy.send_event(UserEvent::BridgeReply { id, ok, payload, error });
            }
        }
    }
}

fn handle(server: &mut Option<(String, String)>, values: &Value, log: &Arc<WorkerLog>) -> (bool, Option<String>, Option<String>) {
    let language = if values.get("language").and_then(Value::as_str) == Some("en") { "en" } else { "zh" };
    let op = values.get("op").and_then(Value::as_str).unwrap_or_default().to_string();
    let Some((base, token)) = server.clone() else {
        return (false, None, Some("服务尚未就绪，请稍后重试。".into()));
    };
    let outcome = match op.as_str() {
        "status" | "enabled" | "save" | "delete" | "duplicate" | "move" | "pin" | "clear" => {
            // "clear" only clears the macOS shortcut; the library answer is
            // the same status refresh.
            let operation = if op == "clear" { "status" } else { op.as_str() };
            call(&base, &token, &json!({ "op": "myCommands", "operation": operation, "value": values.get("value"), "id": values.get("id"), "name": values.get("name"), "instruction": values.get("instruction"), "offset": values.get("offset"), "language": language }), Duration::from_secs(15))
        }
        "try" => {
            call(&base, &token, &json!({ "op": "myCommands", "operation": "try", "name": values.get("name"), "instruction": values.get("instruction"), "sample": values.get("sample") }), Duration::from_secs(120))
        }
        "record" | "cancelRecording" => {
            // No Windows shortcut to record; the page sees the note.
            return (false, None, Some(RECORD_NOTE.into()));
        }
        _ => return (false, None, Some("未知的我的指令操作。".into())),
    };
    match outcome {
        Ok(result) => {
            let mut status = compose_status(result, language);
            if op == "try" {
                // The result has no panel on Windows: surface it through the
                // clipboard (the page shows the note via its issue line).
                let text = status.get("tryText").and_then(Value::as_str).unwrap_or_default().to_string();
                status.as_object_mut().map(|object| object.remove("tryText"));
                let mut message = String::new();
                if !text.is_empty() {
                    match crate::pocket::clipboard::write_clipboard(&crate::pocket::clipboard::WritePayload::Text { text }, true) {
                        Ok(()) => message = TRY_NOTE.into(),
                        Err(error) => {
                            log.append(format!("mycommands try copy failed: {error}\n").as_bytes());
                            message = "试运行完成，但写入剪贴板失败。".into();
                        }
                    }
                }
                if !message.is_empty() {
                    if let Some(object) = status.as_object_mut() {
                        object.insert("issue".into(), Value::String(message));
                    }
                }
            }
            (true, Some(status.to_string()), None)
        }
        Err(error) => (false, None, Some(error)),
    }
}

/// Server result {commands, enabled, issue} (+ try text) → the UI Status.
fn compose_status(mut result: Value, language: &str) -> Value {
    let mut status = json!({
        "accessibility": true,
        "shortcutLabel": "",
        "shortcutReady": false,
        "shortcutIssue": TRIGGER_NOTE,
        "commands": [],
        "enabled": false,
        "issue": "",
    });
    if let (Some(target), Some(source)) = (status.as_object_mut(), result.as_object_mut()) {
        for key in ["commands", "enabled", "issue"] {
            if let Some(value) = source.remove(key) {
                target.insert(key.to_string(), value);
            }
        }
        if let Some(text) = source.remove("text") {
            target.insert("tryText".into(), text);
        }
    }
    let _ = language;
    status
}

fn call(base: &str, token: &str, body: &Value, timeout: Duration) -> Result<Value, String> {
    let agent = ureq::AgentBuilder::new().timeout(timeout).build();
    let response = agent
        .post(&format!("{base}/api/selection"))
        .set("X-Air-Token", token)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
        .map_err(|error| match error {
            ureq::Error::Status(status, response) => {
                let text = response.into_string().unwrap_or_default();
                let message = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|value| value.get("error").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_else(|| text.chars().take(120).collect());
                format!("请求失败（HTTP {status}）：{message}")
            }
            other => format!("无法连接本机服务：{other}"),
        })?;
    let text = response.into_string().map_err(|error| error.to_string())?;
    let value: Value = serde_json::from_str(&text).map_err(|_| "服务返回了无法解析的数据".to_string())?;
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(value.get("error").and_then(Value::as_str).unwrap_or("未知错误").to_string())
    }
}
