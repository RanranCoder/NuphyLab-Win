//! Desktop shelf settings and auto-collection rules (Mac DesktopTools
//! defaults + ShelfCollectionSettings parity). One settings file keeps the
//! option panel state; the collection file mirrors the Mac `collection`
//! defaults payload shape.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Shortcut {
    #[serde(rename = "keyCode")]
    pub key_code: u16,
    pub modifiers: u64,
    #[serde(rename = "mouseButton", skip_serializing_if = "Option::is_none")]
    pub mouse_button: Option<u16>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct ShelfSettings {
    pub enabled: bool,
    pub notch: bool,
    pub edge: String,       // off | left | right | bottom | top
    pub placement: String,  // notch | free | left | right | bottom
    pub thumb: bool,
    pub collapse: bool,
    pub days: f64,
    pub mb: f64,
    #[serde(rename = "batchOp")]
    pub batch_op: String,
    pub keys: Keys,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Keys {
    pub shelf: Option<Shortcut>,
    pub clipboard: Option<Shortcut>,
    pub batch: Option<Shortcut>,
}

impl Default for ShelfSettings {
    fn default() -> Self {
        ShelfSettings {
            enabled: false,
            notch: true,
            edge: "off".into(),
            placement: "notch".into(),
            thumb: true,
            collapse: true,
            days: 7.0,
            mb: 512.0,
            batch_op: "zip".into(),
            keys: Keys::default(),
        }
    }
}

impl ShelfSettings {
    /// Validated option write (Mac DesktopTools.handle option parity).
    pub fn apply_option(&mut self, key: &str, value: &Value) -> Result<(), String> {
        match key {
            "notch" | "thumb" | "collapse" => {
                let flag = value.as_bool().ok_or_else(invalid)?;
                match key {
                    "notch" => self.notch = flag,
                    "thumb" => self.thumb = flag,
                    _ => self.collapse = flag,
                }
            }
            "edge" => {
                let choice = value.as_str().ok_or_else(invalid)?;
                if !["off", "left", "right", "bottom", "top"].contains(&choice) {
                    return Err(invalid());
                }
                self.edge = choice.into();
            }
            "placement" => {
                let choice = value.as_str().ok_or_else(invalid)?;
                if !["notch", "free", "left", "right", "bottom"].contains(&choice) {
                    return Err(invalid());
                }
                self.placement = choice.into();
            }
            "batchOp" => {
                let choice = value.as_str().ok_or_else(invalid)?;
                if !["zip", "ocr", "pdf", "montage", "merge", "compress", "ai"].contains(&choice) {
                    return Err(invalid());
                }
                self.batch_op = choice.into();
            }
            "days" => {
                let amount = value.as_f64().ok_or_else(invalid)?;
                if !(1.0..=365.0).contains(&amount) {
                    return Err(invalid());
                }
                self.days = amount;
            }
            "mb" => {
                let amount = value.as_f64().ok_or_else(invalid)?;
                if !(32.0..=4096.0).contains(&amount) {
                    return Err(invalid());
                }
                self.mb = amount;
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }
}

fn invalid() -> String {
    "此操作不适用于所选内容。 / This action is unavailable for this selection.".into()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WatchRule {
    pub kind: String, // screenshots | downloads | custom
    pub path: String,
    pub shelf: String,
    pub filter: String, // all | images | documents | media
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct CollectionSettings {
    pub enabled: bool,
    pub rules: Vec<WatchRule>,
    #[serde(rename = "customPath", skip_serializing_if = "Option::is_none")]
    pub custom_path: Option<String>,
}

/// `screenshots` / `downloads` resolve to fixed Windows folders; `custom`
/// requires the picked folder. Mac collectionRule parity.
pub fn collection_rule(kind: &str, custom: Option<&str>, target: &str, filter: &str) -> Result<WatchRule, String> {
    let path = match kind {
        "custom" => custom.filter(|path| !path.is_empty()).map(str::to_string),
        "downloads" => Some(crate::win::downloads_dir().to_string_lossy().to_string()),
        "screenshots" => screenshots_dir().map(|dir| dir.to_string_lossy().to_string()),
        _ => return Err(invalid()),
    };
    let Some(path) = path else {
        return Err("原文件无法访问。 / The original file is unavailable.".into());
    };
    Ok(WatchRule { kind: kind.into(), path, shelf: target.into(), filter: filter.into() })
}

/// Windows screenshots default to Pictures\Screenshots (Win+PrintScreen),
/// falling back to the desktop when the folder does not exist yet.
pub fn screenshots_dir() -> Option<std::path::PathBuf> {
    let pictures = crate::win::pictures_dir()?;
    let known = pictures.join("Screenshots");
    if known.is_dir() {
        return Some(known);
    }
    let desktop = crate::win::desktop_dir()?;
    Some(desktop)
}

// ---------------------------------------------------------------------------
// Storage

pub fn load(root: &Path) -> (ShelfSettings, CollectionSettings) {
    let mut settings = ShelfSettings::default();
    let mut keys = Keys::default();
    if let Ok(text) = std::fs::read_to_string(root.join("settings.json")) {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            if let Some(saved) = parsed.get("settings") {
                if let Ok(decoded) = serde_json::from_value::<ShelfSettings>(saved.clone()) {
                    settings = decoded;
                }
            }
            if let Some(saved) = parsed.get("keys") {
                if let Ok(decoded) = serde_json::from_value::<Keys>(saved.clone()) {
                    keys = decoded;
                }
            }
        }
    }
    // Fresh installs start with the Mac initial shortcuts (Mac
    // LabCommandShortcut defaultValue parity).
    if keys.shelf.is_none() && keys.clipboard.is_none() && keys.batch.is_none() {
        keys = default_shortcuts();
    }
    settings.keys = keys;
    let mut collection = CollectionSettings::default();
    if let Ok(text) = std::fs::read_to_string(root.join("collection.json")) {
        if let Ok(decoded) = serde_json::from_str::<CollectionSettings>(&text) {
            collection = decoded;
        }
    }
    (settings, collection)
}

pub fn save(root: &Path, settings: &ShelfSettings, collection: &CollectionSettings) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let keys = serde_json::to_value(&settings.keys).map_err(|e| e.to_string())?;
    let mut settings_value = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    if let Some(object) = settings_value.as_object_mut() {
        object.remove("keys");
    }
    let document = json!({ "version": 1, "settings": settings_value, "keys": keys });
    let temp = root.join(".settings.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(&document).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, root.join("settings.json")).map_err(|e| e.to_string())?;
    let temp = root.join(".collection.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(collection).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, root.join("collection.json")).map_err(|e| e.to_string())
}

/// Default shortcuts (Mac initial option+command+B family mapped to
/// Ctrl+Alt+B / Ctrl+Alt+Shift+B for Windows).
pub fn default_shortcuts() -> Keys {
    Keys {
        shelf: Some(Shortcut { key_code: 0x42, modifiers: 0x0002 | 0x0001, mouse_button: None }),
        clipboard: Some(Shortcut { key_code: 0x42, modifiers: 0x0002 | 0x0001 | 0x0004, mouse_button: None }),
        batch: None,
    }
}
