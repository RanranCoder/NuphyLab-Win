// Transcription and refinement APIs (Windows port of VoiceAPI.swift): ureq
// with redirects disabled (a 3xx must not leak the Authorization header),
// multipart transcription for OpenAI-compatible providers, the Alibaba
// input_audio JSON payload, and the responses/chat cleanup protocols. Error
// copy matches the macOS messages.
use serde_json::{json, Value};

use super::settings::VoiceSettings;

pub const MAX_RESPONSE_BYTES: usize = 1_048_576;

fn http_message(status: u16) -> String {
    match status {
        401 | 403 => format!("接口未授权（{status}），请检查此服务的 API Key 和模型权限。"),
        404 => "接口或模型不存在（404），请检查完整接口地址及语音模型支持情况。".into(),
        413 => "录音超过服务允许的大小，请缩短后重试。".into(),
        429 => "服务限流或额度不足（429），请稍后重试。".into(),
        300..=399 => "接口发生重定向，已停止发送凭据；请使用最终的 HTTPS 接口地址。".into(),
        _ => format!("服务请求失败（{status}），原始转写仍保留在本次结果中。"),
    }
}

fn checked_text(value: &str) -> Result<String, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err("没有识别到可输入的文字。".into());
    }
    if text.len() > 65536 || text.contains('\0') {
        return Err("接口返回格式不兼容，未自动插入。请确认协议设置。".into());
    }
    Ok(text.to_string())
}

fn send(body: &[u8], settings: &VoiceSettings, key: &str, kind: &str) -> Result<Vec<u8>, String> {
    let endpoint = if kind == "asr" { &settings.asr_endpoint } else { &settings.cleanup_endpoint };
    let url = VoiceSettings::endpoint_url(endpoint)?;
    let key = key.trim();
    if key.is_empty() || key.len() > 8192 || key.contains('\n') || key.contains('\0') {
        return Err("请先保存语音输入的 API Key。".into());
    }
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(120))
        .build();
    let response = agent
        .post(&url)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Accept", "application/json")
        .set("Content-Type", content_type(settings))
        .send_bytes(body);
    match response {
        Ok(value) => {
            let mut data = Vec::new();
            let mut reader = value.into_reader();
            // Bound the response like the Mac 1 MiB guard: overlong replies are
            // rejected instead of parsed.
            loop {
                let mut buffer = [0u8; 8192];
                let read = std::io::Read::read(&mut reader, &mut buffer)
                    .map_err(|error| format!("接口返回格式不兼容，未自动插入。请确认协议设置。（{error}）"))?;
                if read == 0 {
                    break;
                }
                data.extend_from_slice(&buffer[..read]);
                if data.len() > MAX_RESPONSE_BYTES {
                    return Err("接口返回格式不兼容，未自动插入。请确认协议设置。".into());
                }
            }
            Ok(data)
        }
        Err(ureq::Error::Status(code, _)) => Err(http_message(code)),
        Err(error) => Err(format!("服务请求失败，原始转写仍保留在本次结果中。（{error}）")),
    }
}

fn audio_size_limit(settings: &VoiceSettings) -> usize {
    match settings.asr_provider.as_str() {
        "alibaba" => 7 * 1024 * 1024,
        "deepseek" => 8 * 1024 * 1024,
        _ => {
            let host = url::Url::parse(&settings.asr_endpoint).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
            if host == "api.siliconflow.cn" { 50 * 1024 * 1024 } else { 25 * 1024 * 1024 }
        }
    }
}

fn multipart(audio: &[u8], settings: &VoiceSettings) -> Vec<u8> {
    let boundary = "NuPhyVoice-7f3c9a2b5d8e4f61";
    let mut body: Vec<u8> = Vec::new();
    let mut field = |name: &str, value: &str| {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    };
    let host = url::Url::parse(&settings.asr_endpoint).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
    if settings.asr_provider == "openai" {
        field("model", &settings.asr_model);
        if host != "api.siliconflow.cn" {
            field("response_format", "json");
        }
        if host == "api.siliconflow.cn" {
            // This API documents file/model only. The full vocabulary still
            // reaches the refinement step.
        } else if settings.asr_model == "gpt-transcribe" {
            for word in &settings.dictionary {
                field("keywords[]", word);
            }
        } else if !settings.dictionary.is_empty() {
            field("prompt", &format!("可能涉及的名称：{}", settings.dictionary.join("、")));
        }
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn content_type(settings: &VoiceSettings) -> &'static str {
    if settings.asr_provider == "alibaba" {
        "application/json"
    } else {
        "multipart/form-data; boundary=NuPhyVoice-7f3c9a2b5d8e4f61"
    }
}

pub fn transcribe(audio: &[u8], settings: &VoiceSettings, key: &str) -> Result<String, String> {
    if audio.is_empty() || audio.len() > audio_size_limit(settings) {
        return Err("录音为空或超过语音接口的大小限制。".into());
    }
    // Mac rejects DeepSeek for non-wav/ogg recordings; the Windows capture is
    // always 16-bit PCM WAV, so DeepSeek proceeds here unconditionally.
    let body = if settings.asr_provider == "alibaba" {
        let payload = json!({
            "model": settings.asr_model,
            "messages": [
                {"role": "system", "content": if settings.dictionary.is_empty() { Value::Null } else { json!(format!("词表：{}", settings.dictionary.join("、"))) }},
                {"role": "user", "content": [{"type": "input_audio", "input_audio": {"data": format!("data:audio/wav;base64,{}", base64_encode(audio))}}]},
            ],
            "stream": false,
            "asr_options": {"enable_itn": false},
        });
        serde_json::to_vec(&payload).map_err(|e| e.to_string())?
    } else {
        multipart(audio, settings)
    };
    let request = send(&body, settings, key, "asr")?;
    parse_transcription(&request, &settings.asr_provider)
}

fn parse_transcription(data: &[u8], provider: &str) -> Result<String, String> {
    if provider == "alibaba" {
        return parse_cleanup(data, "chat");
    }
    let object: Value = serde_json::from_slice(data).map_err(|_| "接口返回格式不兼容，未自动插入。请确认协议设置。".to_string())?;
    if object.get("error").is_some_and(|error| !error.is_null()) {
        return Err("接口返回格式不兼容，未自动插入。请确认协议设置。".into());
    }
    let text = object.get("text").and_then(Value::as_str).ok_or_else(|| "接口返回格式不兼容，未自动插入。请确认协议设置。".to_string())?;
    checked_text(text)
}

fn cleanup_input(text: &str, settings: &VoiceSettings) -> String {
    serde_json::to_string(&json!({
        "transcript": text,
        "options": {"output_shape": "auto", "insertion": "standalone", "chinese_script": "preserve", "short_chat_without_final_period": false},
        "vocabulary": settings.dictionary.iter().map(|word| json!({"canonical": word, "aliases": []})).collect::<Vec<_>>(),
        "style_examples": [],
        "context": {"before": "", "after": ""},
    }))
    .unwrap_or_default()
}

fn cleanup_payload(text: &str, settings: &VoiceSettings, prompt: &str) -> Value {
    let input = cleanup_input(text, settings);
    let mut payload = json!({"model": settings.cleanup_model, "stream": false});
    let object = payload.as_object_mut().expect("cleanup payload object");
    if settings.is_official_cleanup_endpoint() {
        object.insert("service_tier".into(), json!(settings.cleanup_service_tier));
    }
    let no_reasoning = ["gpt-6-luna", "gpt-6.1-terra"].contains(&settings.cleanup_model.as_str());
    if settings.cleanup_protocol == "responses" {
        object.insert("store".into(), json!(false));
        object.insert("instructions".into(), json!(prompt));
        object.insert("input".into(), json!([{"role": "user", "content": [{"type": "input_text", "text": input}]}]));
        object.insert("max_output_tokens".into(), json!(8192));
        if settings.cleanup_model == "gpt-6.1-sol" {
            object.insert("reasoning".into(), json!({"effort": "low"}));
        }
        if no_reasoning {
            object.insert("reasoning".into(), json!({"effort": "none"}));
        }
        if settings.cleanup_model == "deepseek-flash" {
            object.insert("reasoning".into(), json!({"effort": "none"}));
        }
    } else {
        object.insert("messages".into(), json!([
            {"role": "system", "content": prompt},
            {"role": "user", "content": input},
        ]));
        if settings.cleanup_model == "gpt-6.1-sol" || no_reasoning {
            object.insert("reasoning_effort".into(), json!(if no_reasoning { "none" } else { "low" }));
            object.insert("max_completion_tokens".into(), json!(8192));
        } else {
            object.insert("max_tokens".into(), json!(8192));
        }
        if settings.cleanup_model == "deepseek-flash" {
            object.insert("thinking".into(), json!({"type": "disabled"}));
        }
        if let Ok(origin) = VoiceSettings::origin(&settings.cleanup_endpoint) {
            if origin == "https://api.siliconflow.cn:443" {
                object.insert("enable_thinking".into(), json!(false));
            }
        }
        if is_alibaba_endpoint(&settings.cleanup_endpoint) {
            object.insert("enable_thinking".into(), json!(false));
        }
    }
    payload
}

pub fn is_alibaba_endpoint(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(VoiceSettings::endpoint_url(endpoint).unwrap_or_default().as_str()) else { return false };
    if url.scheme() != "https" || (url.port().is_some() && url.port() != Some(443)) {
        return false;
    }
    match url.host_str().map(str::to_lowercase).as_deref() {
        Some("dashscope.aliyuncs.com") | Some("dashscope-intl.aliyuncs.com") => true,
        Some(host) => host.ends_with(".cn-beijing.maas.aliyuncs.com") || host.ends_with(".ap-southeast-1.maas.aliyuncs.com"),
        None => false,
    }
}

pub fn cleanup(text: &str, settings: &VoiceSettings, key: &str, prompt: &str) -> Result<String, String> {
    let text = checked_text(text)?;
    if text.len() > 65536 || prompt.is_empty() || prompt.len() > 65536 {
        return Err("本次文字或整理规则过长，未发送。".into());
    }
    let payload = cleanup_payload(&text, settings, prompt);
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let data = send(&body, settings, key, "cleanup")?;
    let result = parse_cleanup(&data, &settings.cleanup_protocol)?;
    // Reject gross expansion/answer leakage. This is a guard, not semantic proof.
    if result.len() > text.len() * 3 + 300 {
        return Err("模型结果不完整或未返回普通正文，未自动插入。".into());
    }
    Ok(result)
}

fn absent_or_empty(value: Option<&Value>) -> bool {
    value.map(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty)).unwrap_or(true)
}

pub fn parse_cleanup(data: &[u8], protocol: &str) -> Result<String, String> {
    let object: Value = serde_json::from_slice(data).map_err(|_| "接口返回格式不兼容，未自动插入。请确认协议设置。".to_string())?;
    if object.get("error").is_some_and(|error| !error.is_null()) {
        return Err("接口返回格式不兼容，未自动插入。请确认协议设置。".into());
    }
    if protocol == "responses" {
        if object.get("status").and_then(Value::as_str) != Some("completed")
            || object.get("incomplete_details").is_some_and(|value| !value.is_null())
        {
            return Err("模型结果不完整或未返回普通正文，未自动插入。".into());
        }
        let output = object.get("output").and_then(Value::as_array).ok_or_else(|| "接口返回格式不兼容，未自动插入。请确认协议设置。".to_string())?;
        let mut texts = Vec::new();
        for item in output {
            let kind = item.get("type").and_then(Value::as_str).ok_or_else(|| "接口返回格式不兼容，未自动插入。请确认协议设置。".to_string())?;
            if kind == "reasoning" {
                continue;
            }
            if kind != "message"
                || item.get("role").and_then(Value::as_str) != Some("assistant")
                || item.get("status").and_then(Value::as_str) != Some("completed")
            {
                return Err("模型结果不完整或未返回普通正文，未自动插入。".into());
            }
            let contents = item.get("content").and_then(Value::as_array).ok_or_else(|| "模型结果不完整或未返回普通正文，未自动插入。".to_string())?;
            for content in contents {
                if content.get("type").and_then(Value::as_str) != Some("output_text") {
                    return Err("模型结果不完整或未返回普通正文，未自动插入。".into());
                }
                let text = content.get("text").and_then(Value::as_str).ok_or_else(|| "模型结果不完整或未返回普通正文，未自动插入。".to_string())?;
                texts.push(text.to_string());
            }
        }
        if texts.is_empty() {
            return Err("没有识别到可输入的文字。".into());
        }
        return checked_text(&texts.join("\n"));
    }
    let choices = object.get("choices").and_then(Value::as_array).ok_or_else(|| "接口返回格式不兼容，未自动插入。请确认协议设置。".to_string())?;
    if choices.len() != 1 {
        return Err("模型结果不完整或未返回普通正文，未自动插入。".into());
    }
    let choice = &choices[0];
    if choice.get("finish_reason").and_then(Value::as_str) != Some("stop") {
        return Err("模型结果不完整或未返回普通正文，未自动插入。".into());
    }
    let message = choice.get("message").ok_or_else(|| "模型结果不完整或未返回普通正文，未自动插入。".to_string())?;
    if message.get("role").and_then(Value::as_str) != Some("assistant")
        || absent_or_empty(message.get("tool_calls")) == false
        || absent_or_empty(message.get("function_call")) == false
        || message.get("refusal").is_some_and(|value| !value.is_null())
    {
        return Err("模型结果不完整或未返回普通正文，未自动插入。".into());
    }
    let text = message.get("content").and_then(Value::as_str).ok_or_else(|| "模型结果不完整或未返回普通正文，未自动插入。".to_string())?;
    checked_text(text)
}

// Minimal base64 (RFC 4648, padded) for the Alibaba input_audio payload.
pub fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let triple = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        encoded.push(TABLE[(triple >> 18) as usize & 63] as char);
        encoded.push(TABLE[(triple >> 12) as usize & 63] as char);
        encoded.push(if chunk.len() > 1 { TABLE[(triple >> 6) as usize & 63] as char } else { '=' });
        encoded.push(if chunk.len() > 2 { TABLE[triple as usize & 63] as char } else { '=' });
    }
    encoded
}

// ---------------------------------------------------------------------------
// Chunked transcription (Windows port of VoiceAudioChunks): long recordings
// are split at quiet boundaries into bounded WAV parts, uploaded with at most
// two requests in flight, and joined with overlap deduplication.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioChunk {
    pub start: usize,
    pub end: usize,
    pub overlaps_previous: bool,
}

/// Per-request seconds budget by provider (VoiceAudioChunks.secondsPerRequest
/// parity, computed against the 16 kHz capture rate instead of 24 kHz).
pub fn seconds_per_request(settings: &VoiceSettings) -> usize {
    if settings.asr_provider == "deepseek" {
        return 115;
    }
    if settings.asr_provider == "alibaba" {
        // Base64 WAV + vocabulary stays below the documented 10 MB input cap.
        return 140;
    }
    if let Ok(origin) = VoiceSettings::origin(&settings.asr_endpoint) {
        if origin == "https://api.openai.com:443" {
            return 480;
        }
        if origin == "https://api.siliconflow.cn:443" {
            return 900;
        }
    }
    // Conservative default for compatible gateways with unknown limits.
    115
}

/// Searches the tail of `samples` for ≥320 ms of quiet audio (20 ms windows,
/// RMS < 64/32768 and peak < 128/32768 in the Int16 scale the WAV encodes).
/// Returns the absolute cut sample, keeping the last ~7 windows of the quiet
/// run so word endings survive.
fn silence_cut(samples: &[f32], offset: usize) -> Option<usize> {
    let window = super::capture::TARGET_RATE / 50;
    if window == 0 || samples.len() < window {
        return None;
    }
    let rms_limit = 64.0 / 32768.0;
    let peak_limit = 128.0 / 32768.0;
    let mut quiet_windows = 0usize;
    let mut latest: Option<usize> = None;
    let last_start = samples.len().saturating_sub(window);
    for start in (0..=last_start).step_by(window) {
        let mut energy = 0.0f64;
        let mut peak = 0.0f32;
        for value in &samples[start..start + window] {
            let scaled = (*value as f64) * 32768.0;
            energy += scaled * scaled;
            peak = peak.max(value.abs() * 32768.0);
        }
        if (energy / window as f64).sqrt() < rms_limit && peak < peak_limit {
            quiet_windows += 1;
        } else {
            quiet_windows = 0;
        }
        if quiet_windows >= 16 {
            latest = Some(offset + start.saturating_sub(7 * window));
        }
    }
    latest
}

/// Plans the chunk list over the in-memory sample buffer (VoiceAudioChunks
/// .plan parity): prefer a quiet cut inside the last ten seconds of each
/// budget; a forced cut overlaps the previous chunk by 600 ms so word endings
/// are transcribed twice and deduplicated at join time.
pub fn plan_chunks_in(samples: &[f32], seconds_per_request: usize) -> Vec<AudioChunk> {
    let total = samples.len();
    let budget = seconds_per_request.max(2) * super::capture::TARGET_RATE;
    let overlap = super::capture::TARGET_RATE * 3 / 5;
    let mut start = 0usize;
    let mut overlaps = false;
    let mut chunks = Vec::new();
    while start < total {
        let end = (start + budget).min(total);
        if end == total {
            chunks.push(AudioChunk { start, end, overlaps_previous: overlaps });
            break;
        }
        let window_start = (start + budget / 2).max(end.saturating_sub(10 * super::capture::TARGET_RATE));
        let cut = silence_cut(&samples[window_start..end], window_start);
        let boundary = cut.map(|value| value.min(end)).unwrap_or(end).max(start + 1);
        chunks.push(AudioChunk { start, end: boundary, overlaps_previous: overlaps });
        overlaps = cut.is_none();
        start = if overlaps { boundary.saturating_sub(overlap) } else { boundary };
    }
    if chunks.is_empty() {
        chunks.push(AudioChunk { start: 0, end: total, overlaps_previous: false });
    }
    chunks
}

/// Joins chunk transcripts (VoiceAudioChunks.join parity): only artificial,
/// overlapping cuts are deduplicated (≥6 shared characters within the 80-char
/// edge windows); separate thoughts never merge.
pub fn join_parts(parts: &[String], chunks: &[AudioChunk]) -> String {
    let mut result = String::new();
    for (index, part) in parts.iter().enumerate() {
        let mut next = part.trim().to_string();
        let mut joined_overlap = false;
        if index > 0 && chunks[index].overlaps_previous {
            let tail: Vec<char> = result.chars().rev().take(80).collect::<Vec<_>>().into_iter().rev().collect();
            let head: Vec<char> = next.chars().take(80).collect();
            let maximum = tail.len().min(head.len());
            if maximum >= 6 {
                for count in (6..=maximum).rev() {
                    if tail[tail.len() - count..] == head[..count] {
                        next = next.chars().skip(count).collect();
                        joined_overlap = true;
                        break;
                    }
                }
            }
        }
        if !next.is_empty() {
            if !result.is_empty() && !joined_overlap {
                result.push('\n');
            }
            result.push_str(&next);
        }
    }
    result
}

/// The transcription entry the session pipeline uses: whole recordings go out
/// as one bounded request; long ones are planned into chunks uploaded with at
/// most two requests in flight (order preserved, never partial on error).
pub fn transcribe_samples(samples: &[f32], settings: &VoiceSettings, key: &str) -> Result<String, String> {
    if samples.is_empty() {
        return Err("没有录到声音，请检查麦克风后重试。".into());
    }
    let chunks = plan_chunks_in(samples, seconds_per_request(settings));
    if chunks.len() <= 1 {
        let audio = super::capture::wav_bytes(samples);
        return transcribe(&audio, settings, key);
    }
    let parts = std::sync::Mutex::new(vec![String::new(); chunks.len()]);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let abort = std::sync::atomic::AtomicBool::new(false);
    let first_error: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..2.min(chunks.len()) {
            workers.push(scope.spawn(|| loop {
                if abort.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if index >= chunks.len() {
                    return;
                }
                let chunk = &chunks[index];
                let audio = super::capture::wav_bytes(&samples[chunk.start..chunk.end]);
                match transcribe(&audio, settings, key) {
                    Ok(text) => parts.lock().unwrap()[index] = text,
                    Err(error) => {
                        let mut slot = first_error.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        drop(slot);
                        abort.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    if let Some(error) = first_error.into_inner().unwrap_or(None) {
        return Err(error);
    }
    let parts = parts.into_inner().unwrap_or_default();
    if parts.iter().any(String::is_empty) {
        return Err("接口返回格式不兼容，未自动插入。请确认协议设置。".into());
    }
    Ok(join_parts(&parts, &chunks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voiceinput::capture::TARGET_RATE;

    fn settings(endpoint: &str, provider: &str) -> VoiceSettings {
        let mut value = VoiceSettings::default();
        value.asr_endpoint = endpoint.to_string();
        value.cleanup_endpoint = "https://api.openai.com/v1/responses".to_string();
        value.asr_provider = provider.to_string();
        value
    }

    #[test]
    fn seconds_per_request_follows_the_provider_limits() {
        assert_eq!(seconds_per_request(&settings("https://api.openai.com/v1/audio/transcriptions", "openai")), 480);
        assert_eq!(seconds_per_request(&settings("https://api.siliconflow.cn/v1/audio/transcriptions", "openai")), 900);
        assert_eq!(seconds_per_request(&settings("https://api.deepseek.com/v1/audio/transcriptions", "deepseek")), 115);
        assert_eq!(seconds_per_request(&settings("https://dashscope.aliyuncs.com/api/v1/services/audio", "alibaba")), 140);
        assert_eq!(seconds_per_request(&settings("https://gateway.example.com/v1/asr", "openai")), 115);
    }

    #[test]
    fn short_audio_is_a_single_chunk() {
        let samples = vec![0.0f32; TARGET_RATE * 30];
        let chunks = plan_chunks_in(&samples, 480);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks[0].end, samples.len());
        assert!(!chunks[0].overlaps_previous);
    }

    #[test]
    fn long_audio_without_quiet_ranges_forces_overlapping_cuts() {
        // Constant loud tone: no silence anywhere.
        let samples = vec![0.5f32; TARGET_RATE * 240];
        let chunks = plan_chunks_in(&samples, 60);
        assert!(chunks.len() >= 3, "240s at a 60s budget needs 4 chunks, got {}", chunks.len());
        for pair in chunks.windows(2) {
            assert!(pair[1].start < pair[1].end);
            if pair[1].overlaps_previous {
                assert!(pair[1].start < pair[0].end, "overlap cuts share audio with the previous chunk");
            } else {
                assert_eq!(pair[1].start, pair[0].end, "quiet cuts are contiguous");
            }
        }
    }

    #[test]
    fn quiet_ranges_cut_chunks_without_overlap() {
        // 90 s of loud audio with a one-second silence band at 870_000
        // samples — inside the first chunk's cut-search window (the last ten
        // seconds of the 60 s budget, i.e. [800_000, 960_000)).
        let mut samples = vec![0.5f32; TARGET_RATE * 90];
        for value in &mut samples[870_000..886_000] {
            *value = 0.0;
        }
        let chunks = plan_chunks_in(&samples, 60);
        assert_eq!(chunks.len(), 2, "a quiet cut splits without a forced overlap");
        assert!(!chunks[1].overlaps_previous, "a quiet cut needs no overlap");
        assert_eq!(chunks[0].end, chunks[1].start);
        // The cut lands inside the silence band (7-window backoff included).
        assert!(chunks[0].end >= 869_000 && chunks[0].end <= 886_000, "cut at {} outside band", chunks[0].end);
    }

    #[test]
    fn join_dedups_only_overlapping_cuts() {
        let chunks = [
            AudioChunk { start: 0, end: 100, overlaps_previous: false },
            AudioChunk { start: 94, end: 200, overlaps_previous: true },
            AudioChunk { start: 200, end: 300, overlaps_previous: false },
        ];
        // Seven shared characters inside the 80-char edge windows dedup on
        // the overlapping cut; the plain boundary joins with a newline.
        let parts = [
            "今天天气很不错".to_string(),
            "今天天气很不错我们就出发吧".to_string(),
            "另外一件事".to_string(),
        ];
        assert_eq!(join_parts(&parts, &chunks), "今天天气很不错我们就出发吧\n另外一件事");
        // Fewer than 6 shared characters never dedup, even on overlapping cuts.
        let two = [
            AudioChunk { start: 0, end: 100, overlaps_previous: false },
            AudioChunk { start: 98, end: 200, overlaps_previous: true },
        ];
        let parts = ["天气很好".to_string(), "很好".to_string()];
        assert_eq!(join_parts(&parts, &two), "天气很好\n很好");
    }

    #[test]
    fn base64_round_trip_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn cleanup_parser_accepts_completed_responses_and_plain_chat() {
        let responses = serde_json::json!({
            "status": "completed",
            "output": [
                {"type": "reasoning", "content": []},
                {"type": "message", "role": "assistant", "status": "completed",
                 "content": [{"type": "output_text", "text": "整理好的正文。"}]},
            ],
        });
        assert_eq!(parse_cleanup(&serde_json::to_vec(&responses).unwrap(), "responses").unwrap(), "整理好的正文。");

        let chat = serde_json::json!({
            "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "聊天正文。"}}],
        });
        assert_eq!(parse_cleanup(&serde_json::to_vec(&chat).unwrap(), "chat").unwrap(), "聊天正文。");
    }

    #[test]
    fn cleanup_parser_rejects_incomplete_and_leaky_replies() {
        // Non-completed status.
        let incomplete = serde_json::json!({"status": "incomplete", "output": []});
        assert!(parse_cleanup(&serde_json::to_vec(&incomplete).unwrap(), "responses").is_err());
        // Tool calls leak through in chat protocol.
        let tool_call = serde_json::json!({
            "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "x",
             "tool_calls": [{"id": "1"}]}}],
        });
        assert!(parse_cleanup(&serde_json::to_vec(&tool_call).unwrap(), "chat").is_err());
        // Explicit error object.
        let error = serde_json::json!({"error": {"message": "rate limited"}});
        assert!(parse_cleanup(&serde_json::to_vec(&error).unwrap(), "chat").is_err());
    }
}
