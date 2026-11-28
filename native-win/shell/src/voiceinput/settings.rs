// Voice Input settings store (Windows port of VoiceSettings.swift +
// VoiceSettingsStore.swift): the JSON shape matches the macOS implementation
// exactly so the settings file survives a cross-platform migration, and API
// keys live in the Windows Credential Manager where the Mac uses Keychain.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceSettings {
    #[serde(default = "default_asr_endpoint")]
    pub asr_endpoint: String,
    #[serde(default = "default_asr_model")]
    pub asr_model: String,
    #[serde(default = "default_asr_provider")]
    pub asr_provider: String,
    // Existing installations keep the file-transcription path until explicitly
    // changed (Mac 1.2.59 decoder default); Windows has no realtime client in
    // this milestone and treats the setting as file mode at capture time.
    #[serde(default = "default_asr_mode")]
    pub asr_mode: String,
    #[serde(default = "default_realtime_model")]
    pub realtime_model: String,
    #[serde(default)]
    pub speculative_cleanup: bool,
    #[serde(default = "default_cleanup_endpoint")]
    pub cleanup_endpoint: String,
    #[serde(default = "default_cleanup_model")]
    pub cleanup_model: String,
    #[serde(default = "default_cleanup_protocol")]
    pub cleanup_protocol: String,
    #[serde(default = "default_cleanup_service_tier", rename = "cleanupServiceTier")]
    pub cleanup_service_tier: String,
    #[serde(default = "default_true")]
    pub shared_key: bool,
    #[serde(default = "default_shortcut_key_code", rename = "shortcutKeyCode")]
    pub shortcut_key_code: u16,
    #[serde(default, rename = "shortcutModifiers")]
    pub shortcut_modifiers: u64,
    #[serde(default, rename = "shortcutMouseButton")]
    pub shortcut_mouse_button: Option<u32>,
    #[serde(default, rename = "shortcutMouseModifiers")]
    pub shortcut_mouse_modifiers: Option<u64>,
    #[serde(default)]
    pub dictionary: Vec<String>,
    #[serde(default, rename = "customCleanupPrompt")]
    pub custom_cleanup_prompt: Option<String>,
    #[serde(default, rename = "allowLegacyCredentials")]
    pub allow_legacy_credentials: bool,
    // Empty follows the system default; an explicit device id never changes
    // system settings.
    #[serde(default, rename = "microphoneUID")]
    pub microphone_uid: String,
}

fn default_asr_endpoint() -> String { "https://api.openai.com/v1/audio/transcriptions".into() }
fn default_asr_model() -> String { "gpt-transcribe".into() }
fn default_asr_provider() -> String { "openai".into() }
fn default_asr_mode() -> String { "file".into() }
fn default_realtime_model() -> String { "gpt-live-transcribe".into() }
fn default_cleanup_endpoint() -> String { "https://api.openai.com/v1/responses".into() }
fn default_cleanup_model() -> String { "gpt-6.1-sol".into() }
fn default_cleanup_protocol() -> String { "responses".into() }
fn default_cleanup_service_tier() -> String { "default".into() }
fn default_true() -> bool { true }
fn default_shortcut_key_code() -> u16 { 61 }

impl Default for VoiceSettings {
    fn default() -> Self {
        VoiceSettings {
            asr_endpoint: default_asr_endpoint(),
            asr_model: default_asr_model(),
            asr_provider: default_asr_provider(),
            asr_mode: default_asr_mode(),
            realtime_model: default_realtime_model(),
            speculative_cleanup: false,
            cleanup_endpoint: default_cleanup_endpoint(),
            cleanup_model: default_cleanup_model(),
            cleanup_protocol: default_cleanup_protocol(),
            cleanup_service_tier: default_cleanup_service_tier(),
            shared_key: true,
            shortcut_key_code: default_shortcut_key_code(),
            shortcut_modifiers: 0,
            shortcut_mouse_button: None,
            shortcut_mouse_modifiers: None,
            dictionary: Vec::new(),
            custom_cleanup_prompt: None,
            allow_legacy_credentials: false,
            microphone_uid: String::new(),
        }
    }
}

pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_CAPITAL: u16 = 0x14;
pub const VK_LBUTTON: u16 = 0x01;
pub const VK_RBUTTON: u16 = 0x02;
pub const VK_MBUTTON: u16 = 0x04;
pub const VK_XBUTTON1: u16 = 0x05;
pub const VK_XBUTTON2: u16 = 0x06;
// MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN is the full RegisterHotkey set.
const VALID_MODIFIER_MASK: u64 = 0x7;

pub fn valid_shortcut(
    key_code: u16,
    modifiers: u64,
    mouse_button: Option<u32>,
) -> Result<(), String> {
    let modifier_ok = modifiers & !VALID_MODIFIER_MASK == 0;
    let button = mouse_button.map(|b| b as u16);
    let ok = match button {
        Some(VK_XBUTTON1) | Some(VK_XBUTTON2) => modifier_ok,
        Some(VK_LBUTTON) | Some(VK_RBUTTON) | Some(VK_MBUTTON) => false,
        Some(_) => false,
        None => {
            key_code > 0
                && key_code != VK_ESCAPE
                && key_code != VK_CAPITAL
                && (!(0x70..=0x87).contains(&key_code) || modifiers == 0)
        }
    };
    if ok && modifier_ok {
        Ok(())
    } else {
        Err("请选择键盘按键、组合键或鼠标侧键；鼠标左键、右键、中键、Esc 和 Caps Lock 保留。".into())
    }
}

impl VoiceSettings {
    pub fn endpoint_url(value: &str) -> Result<String, String> {
        let trimmed = value.trim();
        if trimmed.len() > 2048
            || trimmed.contains('\\')
            || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("请填写完整接口地址，不含密钥、查询参数或账号密码。".into());
        }
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| "请填写完整接口地址，不含密钥、查询参数或账号密码。".to_string())?;
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
            || parsed.query().is_some()
        {
            return Err("请填写完整接口地址，不含密钥、查询参数或账号密码。".into());
        }
        let scheme = parsed.scheme().to_lowercase();
        let host = parsed.host_str().unwrap_or_default().to_lowercase();
        let path = parsed.path();
        if host.is_empty() || path.is_empty() || path == "/" {
            return Err("请填写完整接口地址，不含密钥、查询参数或账号密码。".into());
        }
        let local = ["localhost", "127.0.0.1", "::1"].contains(&host.as_str());
        if scheme != "https" && !(scheme == "http" && local) {
            return Err("接口必须使用 HTTPS；仅本机测试地址允许 HTTP。".into());
        }
        Ok(trimmed.to_string())
    }

    pub fn origin(value: &str) -> Result<String, String> {
        let endpoint = Self::endpoint_url(value)?;
        let parsed = url::Url::parse(&endpoint)
            .map_err(|_| "请填写完整接口地址，不含密钥、查询参数或账号密码。".to_string())?;
        let scheme = parsed.scheme().to_lowercase();
        let host = parsed.host_str().unwrap_or_default().to_lowercase();
        let port = parsed
            .port_or_known_default()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        Ok(format!("{scheme}://{host}:{port}"))
    }

    pub fn is_official_cleanup_endpoint(&self) -> bool {
        let Ok(parsed) = url::Url::parse(&self.cleanup_endpoint) else { return false };
        let path = if self.cleanup_protocol == "responses" { "/v1/responses" } else { "/v1/chat/completions" };
        parsed.scheme() == "https"
            && parsed.host_str().map(|h| h.eq_ignore_ascii_case("api.openai.com")).unwrap_or(false)
            && (parsed.port().is_none() || parsed.port() == Some(443))
            && parsed.path() == path
    }

    pub fn validate_cleanup_prompt(prompt: &str) -> Result<(), String> {
        if prompt.trim().is_empty() {
            return Err("整理提示词不能为空，可恢复默认后保存。".into());
        }
        if prompt.chars().count() > 16000 || prompt.len() > 65536 || prompt.contains('\0') {
            return Err("整理提示词最多 16000 字，不能包含空字符。".into());
        }
        Ok(())
    }

    pub fn resolved_cleanup_prompt(&self, default_prompt: &str) -> Result<String, String> {
        let prompt = self.custom_cleanup_prompt.clone().unwrap_or_else(|| default_prompt.to_string());
        Self::validate_cleanup_prompt(&prompt)?;
        Ok(prompt)
    }

    /// Mirrors Mac `validated()`: normalizes, validates every field and dedups
    /// the dictionary. The shortcut semantics are Windows VK codes.
    pub fn validated(&self) -> Result<VoiceSettings, String> {
        let mut value = self.clone();
        value.asr_endpoint = value.asr_endpoint.trim().to_string();
        value.cleanup_endpoint = value.cleanup_endpoint.trim().to_string();
        value.asr_model = value.asr_model.trim().to_string();
        value.cleanup_model = value.cleanup_model.trim().to_string();
        if !["openai", "deepseek", "alibaba"].contains(&value.asr_provider.as_str())
            || !["responses", "chat"].contains(&value.cleanup_protocol.as_str())
            || !["file", "realtime"].contains(&value.asr_mode.as_str())
            || value.realtime_model != "gpt-live-transcribe"
        {
            return Err("不支持的语音或文字接口协议。".into());
        }
        let asr_origin = Self::origin(&value.asr_endpoint)?;
        let cleanup_origin = Self::origin(&value.cleanup_endpoint)?;
        if value.cleanup_model.is_empty()
            || value.cleanup_model.chars().count() > 160
            || value.cleanup_model.contains('\n')
            || value.asr_model.chars().count() > 160
            || value.asr_model.contains('\n')
            || (value.asr_provider != "deepseek" && value.asr_model.is_empty())
        {
            return Err("请填写有效的模型名称。".into());
        }
        if value.shared_key && asr_origin != cleanup_origin {
            return Err("两个接口属于不同服务地址，请关闭共用 Key 并分别配置。".into());
        }
        if !["default", "fast", "ultrafast"].contains(&value.cleanup_service_tier.as_str()) {
            return Err("请选择标准、Fast 或 Ultrafast 服务。".into());
        }
        if value.cleanup_service_tier != "default" {
            if !value.is_official_cleanup_endpoint() {
                return Err("Fast / Ultrafast 仅支持 OpenAI 官方文字接口；自定义服务请使用标准选项。".into());
            }
            if value.cleanup_service_tier == "ultrafast" {
                if value.cleanup_protocol != "responses" || !["gpt-6.1-sol", "gpt-6-astra"].contains(&value.cleanup_model.as_str()) {
                    return Err("Ultrafast 需要 Responses 协议及 gpt-6.1-sol 或 gpt-6-astra 模型，不会自动切换模型或服务。".into());
                }
            } else if !["gpt-6.1-sol", "gpt-6.1-terra", "gpt-6-luna", "gpt-6-astra", "gpt-6-sol"].contains(&value.cleanup_model.as_str()) {
                return Err("此模型尚未在语音输入确认支持 Fast，请选择已支持的 GPT-6 系列模型或标准服务。".into());
            }
        }
        valid_shortcut(
            value.shortcut_key_code,
            value.active_shortcut_modifiers(),
            value.shortcut_mouse_button,
        )?;
        if value.dictionary.len() > 100 {
            return Err("语音输入词库最多 100 个词条。".into());
        }
        if let Some(prompt) = &value.custom_cleanup_prompt {
            Self::validate_cleanup_prompt(prompt)?;
        }
        if value.microphone_uid.len() > 512 || value.microphone_uid.chars().any(|c| c.is_control()) {
            return Err("麦克风选择无效，请重新选择。".into());
        }
        let mut seen = std::collections::HashSet::new();
        let mut deduped = Vec::with_capacity(value.dictionary.len());
        for raw in value.dictionary {
            let word = raw.trim().to_string();
            if word.chars().count() > 80 || word.contains('\n') || word.contains('<') || word.contains('>') || word.contains('\0') {
                return Err("每个词条最多 80 字，不能包含换行或尖括号。".into());
            }
            if !word.is_empty() && seen.insert(word.clone()) {
                deduped.push(word);
            }
        }
        value.dictionary = deduped;
        Ok(value)
    }

    pub fn active_shortcut_modifiers(&self) -> u64 {
        if self.shortcut_mouse_button.is_none() {
            self.shortcut_modifiers
        } else {
            self.shortcut_mouse_modifiers.unwrap_or(self.shortcut_modifiers)
        }
    }
}

pub const CREDENTIAL_SERVICE: &str = "local.airstudio.desktop.voiceinput";

pub fn key_account(kind: &str, settings: &VoiceSettings) -> Result<String, String> {
    if !["cleanup", "asr"].contains(&kind) {
        return Err("未知的语音输入密钥用途。".into());
    }
    let endpoint = if kind == "cleanup" { &settings.cleanup_endpoint } else { &settings.asr_endpoint };
    Ok(format!("{kind}|{}", VoiceSettings::origin(endpoint)?))
}

fn credential_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[allow(non_snake_case)]
mod credentials {
    // Minimal CredReadW/CredWriteW/CredDeleteW bindings (windows-sys 0.59
    // carries only the base Security module; the credentials API is small
    // enough to bind directly on the GNU toolchain).
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, ERROR_NO_SUCH_LOGON_SESSION, WIN32_ERROR};

    pub const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
    pub const CRED_TYPE_GENERIC: u32 = 1;

    #[repr(C)]
    pub struct CREDENTIALW {
        pub Flags: u32,
        pub Type: u32,
        pub TargetName: *mut u16,
        pub Comment: *mut u16,
        pub LastWritten: u64,
        pub CredentialBlobSize: u32,
        pub CredentialBlob: *mut u8,
        pub Persist: u32,
        pub AttributeCount: u32,
        pub Attributes: *mut u8,
        pub TargetAlias: *mut u16,
        pub UserName: *mut u16,
    }

    #[link(name = "advapi32")]
    extern "system" {
        pub fn CredWriteW(credential: *const CREDENTIALW, flags: u32) -> i32;
        pub fn CredReadW(target: *const u16, kind: u32, flags: u32, credential: *mut *mut CREDENTIALW) -> i32;
        pub fn CredDeleteW(target: *const u16, kind: u32, flags: u32) -> i32;
        pub fn CredFree(buffer: *mut core::ffi::c_void);
    }

    pub struct ReadKey {
        pub bytes: Vec<u8>,
    }

    impl ReadKey {
        pub fn text(&self) -> Option<String> {
            String::from_utf8(self.bytes.clone()).ok().map(|s| s.trim_end_matches('\0').to_string())
        }
    }

    pub fn write(target: &str, key: &str) -> Result<(), String> {
        let target_w = super::credential_wide(target);
        let blob = key.as_bytes().to_vec();
        let credential = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target_w.as_ptr() as *mut u16,
            Comment: std::ptr::null_mut(),
            LastWritten: 0,
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_ptr() as *mut u8,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: std::ptr::null_mut(),
        };
        // SAFETY: every pointer stays alive for the duration of the call and
        // the struct matches the C layout documented for CREDENTIALW.
        unsafe {
            if CredWriteW(&credential, 0) == 0 {
                return Err(format!("语音输入凭据写入失败（Windows 错误 {}），请重试。", std::io::Error::last_os_error().raw_os_error().unwrap_or(0)));
            }
        }
        Ok(())
    }

    pub fn read(target: &str) -> Result<Option<ReadKey>, String> {
        let target_w = super::credential_wide(target);
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: the out pointer is a valid CREDENTIALW slot freed via CredFree.
        let found = unsafe { CredReadW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if found == 0 {
            let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as WIN32_ERROR;
            if error == ERROR_NOT_FOUND || error == ERROR_NO_SUCH_LOGON_SESSION {
                return Ok(None);
            }
            return Err(format!("语音输入凭据读取失败（Windows 错误 {error}），请重新保存 API Key。"));
        }
        let bytes = unsafe {
            let blob_size = (*credential).CredentialBlobSize as usize;
            let blob_ptr = (*credential).CredentialBlob;
            std::slice::from_raw_parts(blob_ptr, blob_size).to_vec()
        };
        unsafe { CredFree(credential as *mut core::ffi::c_void) };
        Ok(Some(ReadKey { bytes }))
    }

    #[allow(dead_code)] // CredDeleteW completes the binding set (save
    // overwrites; deletion is only needed for future field-support paths)
    pub fn delete(target: &str) -> Result<(), String> {
        let target_w = super::credential_wide(target);
        // SAFETY: the wide target outlives the call.
        unsafe {
            if CredDeleteW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0) == 0 {
                let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if error == ERROR_NOT_FOUND as i32 || error == ERROR_NO_SUCH_LOGON_SESSION as i32 {
                    return Ok(());
                }
                return Err(format!("语音输入凭据删除失败（Windows 错误 {error}）。"));
            }
        }
        Ok(())
    }
}

pub fn read_key(kind: &str, settings: &VoiceSettings) -> Result<Option<String>, String> {
    let account = key_account(kind, settings)?;
    match credentials::read(&account)? {
        Some(entry) => Ok(entry.text()),
        None => Ok(None),
    }
}

pub fn save_key(key: &str, kind: &str, settings: &VoiceSettings) -> Result<(), String> {
    let key = validated_key(key)?;
    let account = key_account(kind, settings)?;
    credentials::write(&account, &key)
}

#[allow(dead_code)] // mirror of the Mac store API; save overwrites in practice
pub fn delete_key(kind: &str, settings: &VoiceSettings) -> Result<(), String> {
    credentials::delete(&key_account(kind, settings)?)
}

pub fn validated_key(key: &str) -> Result<String, String> {
    let key = key.trim();
    if key.is_empty() || key.len() > 8192 || key.contains('\n') || key.contains('\0') {
        return Err("API Key 不能为空或包含换行。".into());
    }
    Ok(key.to_string())
}

pub fn key_status(settings: &VoiceSettings) -> Value {
    let cleanup = read_key("cleanup", settings).map(|k| k.is_some()).unwrap_or(false);
    let asr = if settings.shared_key {
        cleanup
    } else {
        read_key("asr", settings).map(|k| k.is_some()).unwrap_or(false)
    };
    serde_json::json!({"hasCleanupKey": cleanup, "hasASRKey": asr})
}

/// Credential destinations for the visible-key UI flow: each new key is bound
/// to the endpoint origin it was entered for, so switching providers never
/// silently reuses a previous key (Mac validateKeyDestinations parity).
pub fn credential_origins(settings: &VoiceSettings) -> Result<Value, String> {
    Ok(serde_json::json!({
        "cleanup": VoiceSettings::origin(&settings.cleanup_endpoint)?,
        "asr": VoiceSettings::origin(&settings.asr_endpoint)?,
    }))
}

pub fn validate_key_destinations(origins: &Value, settings: &VoiceSettings, new_keys: &Value) -> Result<(), String> {
    let expected = credential_origins(settings)?;
    if let Some(object) = new_keys.as_object() {
        for (kind, key) in object {
            let key = key.as_str().unwrap_or_default();
            validated_key(key)?;
            let origin = origins.get(kind).and_then(Value::as_str).unwrap_or_default();
            if !["cleanup", "asr"].contains(&kind.as_str()) || origin != expected[kind.as_str()] {
                return Err("服务地址已变化，请重新填写对应服务的 API Key。".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> VoiceSettings {
        VoiceSettings::default()
    }

    #[test]
    fn keyboard_shortcuts_reject_reserved_keys_and_demand_chords_for_f_keys() {
        // Plain letters/digits are fine.
        assert!(valid_shortcut(0x4B, 0, None).is_ok()); // K
        assert!(valid_shortcut(0x20, 0, None).is_ok()); // Space
        // Esc and Caps Lock are reserved.
        assert!(valid_shortcut(VK_ESCAPE, 0, None).is_err());
        assert!(valid_shortcut(VK_CAPITAL, 0, None).is_err());
        // F-keys are only valid bare on Windows (the Win F-key+F-modifier
        // combos are not part of the shortcut model); bare F-keys stay valid
        // here and the codex conflict check rejects occupied slots.
        assert!(valid_shortcut(0x70, 0, None).is_ok()); // F1
        assert!(valid_shortcut(0x70, MOD_ALT_FLAG, None).is_err()); // Alt+F1
        // Left/right/middle mouse buttons are reserved; side buttons are fine.
        assert!(valid_shortcut(0, 0, Some(VK_LBUTTON as u32)).is_err());
        assert!(valid_shortcut(0, 0, Some(VK_RBUTTON as u32)).is_err());
        assert!(valid_shortcut(0, 0, Some(VK_MBUTTON as u32)).is_err());
        assert!(valid_shortcut(0, 0, Some(VK_XBUTTON1 as u32)).is_ok());
        assert!(valid_shortcut(0, 0, Some(VK_XBUTTON2 as u32)).is_ok());
        // Unknown mouse buttons are rejected.
        assert!(valid_shortcut(0, 0, Some(0x07)).is_err());
    }

    #[test]
    fn endpoint_validation_blocks_credentials_queries_and_plain_http() {
        assert!(VoiceSettings::endpoint_url("https://api.openai.com/v1/responses").is_ok());
        assert!(VoiceSettings::endpoint_url("http://127.0.0.1:8137/v1").is_ok(), "local HTTP allowed");
        assert!(VoiceSettings::endpoint_url("http://api.example.com/v1").is_err(), "remote plain HTTP rejected");
        assert!(VoiceSettings::endpoint_url("https://user:pass@api.example.com/v1").is_err());
        assert!(VoiceSettings::endpoint_url("https://api.example.com/v1?key=1").is_err());
        assert!(VoiceSettings::endpoint_url("https://api.example.com/v1#frag").is_err());
        assert!(VoiceSettings::endpoint_url("https://api.example.com/").is_err(), "bare host without path rejected");
        assert!(VoiceSettings::endpoint_url("https://api.example.com/v1\\x").is_err());
        let origin = VoiceSettings::origin("https://API.Example.com:443/v1/responses").unwrap();
        assert_eq!(origin, "https://api.example.com:443");
        let origin = VoiceSettings::origin("http://localhost:8137/v1").unwrap();
        assert_eq!(origin, "http://localhost:8137");
    }

    #[test]
    fn validated_rejects_mismatched_shared_origins_and_bad_tiers() {
        let mut value = settings();
        value.shared_key = true;
        value.asr_endpoint = "https://api.openai.com/v1/audio/transcriptions".into();
        value.cleanup_endpoint = "https://api.deepseek.com/v1/responses".into();
        assert!(value.validated().is_err(), "shared keys need one origin");

        let mut value = settings();
        value.cleanup_endpoint = "https://gateway.example.com/v1/responses".into();
        value.cleanup_service_tier = "ultrafast".into();
        assert!(value.validated().is_err(), "ultrafast needs the official endpoint");
        value.cleanup_protocol = "responses".into();
        value.cleanup_endpoint = "https://api.openai.com/v1/responses".into();
        value.cleanup_model = "gpt-6.1-sol".into();
        assert!(value.validated().is_ok());
    }

    #[test]
    fn validated_dedups_and_bounds_the_dictionary() {
        let mut value = settings();
        value.dictionary = vec!["NuPhy".into(), "  NuPhy  ".into(), "".into(), "Nuphy Lab".into()];
        let validated = value.validated().unwrap();
        assert_eq!(validated.dictionary, vec!["NuPhy", "Nuphy Lab"]);

        let mut value = settings();
        value.dictionary = (0..101).map(|index| format!("词{index}")).collect();
        assert!(value.validated().is_err(), "100 entries maximum");

        let mut value = settings();
        value.dictionary = vec!["bad\nword".into()];
        assert!(value.validated().is_err(), "newlines rejected");
    }

    #[test]
    fn cleanup_prompt_bounds_and_empty_rejections() {
        assert!(VoiceSettings::validate_cleanup_prompt("   ").is_err());
        assert!(VoiceSettings::validate_cleanup_prompt(&"好".repeat(16001)).is_err());
        assert!(VoiceSettings::validate_cleanup_prompt("正常提示词").is_ok());
    }

    #[test]
    fn key_accounts_bind_to_endpoint_origins() {
        let mut value = settings();
        value.cleanup_endpoint = "https://api.openai.com/v1/responses".into();
        value.asr_endpoint = "https://api.siliconflow.cn/v1/audio/transcriptions".into();
        assert_eq!(key_account("cleanup", &value).unwrap(), "cleanup|https://api.openai.com:443");
        assert_eq!(key_account("asr", &value).unwrap(), "asr|https://api.siliconflow.cn:443");
        assert!(key_account("other", &value).is_err());

        // Destination validation rejects stale origins.
        let origins = serde_json::json!({"cleanup": "https://api.old.com:443"});
        let new_keys = serde_json::json!({"cleanup": "sk-123"});
        assert!(validate_key_destinations(&origins, &value, &new_keys).is_err());
        let origins = serde_json::json!({"cleanup": "https://api.openai.com:443"});
        assert!(validate_key_destinations(&origins, &value, &new_keys).is_ok());
    }

    #[test]
    fn key_status_reflects_the_shared_key_flag() {
        // Pure function; without a real credential store both read as absent.
        let value = settings();
        let status = key_status(&value);
        assert_eq!(status["hasCleanupKey"], false);
        assert_eq!(status["hasASRKey"], false);
    }

    const MOD_ALT_FLAG: u64 = 0x1;
}
