//! Cat appearance model (Mac KeyBuddyAppearance parity): the style is a
//! small JSON document the vision model returns; five presets mirror the
//! built-in cats. `from_model` keeps the Mac validation chain (≤4096 bytes,
//! fenced-JSON stripping, `{"subject":"no_cat"}` rejection, allow-listed
//! keys, coat required, pattern defaults to solid and seeds the preset
//! base).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn zh_en(zh: &str, en: &str) -> String {
    format!("{zh} / {en}")
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Pattern {
    Solid,
    Tabby,
    Tuxedo,
    Calico,
    Point,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Coat {
    Charcoal,
    Slate,
    Silver,
    Ivory,
    Ginger,
    Cream,
    Brown,
    Chocolate,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Eye {
    Leaf,
    Amber,
    Aqua,
    Blue,
    Hazel,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Ear {
    Pointed,
    Rounded,
    Tall,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Face {
    Classic,
    Round,
    Narrow,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Eyes {
    Standard,
    Wide,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Appearance {
    pub pattern: Pattern,
    pub coat: Coat,
    pub marking: Coat,
    pub eyes: Eye,
    pub ears: Ear,
    pub face: Face,
    #[serde(rename = "eyeShape")]
    pub eye_shape: Eyes,
}

impl Appearance {
    pub fn black() -> Appearance {
        Appearance { pattern: Pattern::Solid, coat: Coat::Charcoal, marking: Coat::Slate, eyes: Eye::Leaf, ears: Ear::Pointed, face: Face::Classic, eye_shape: Eyes::Standard }
    }

    pub fn tabby() -> Appearance {
        Appearance { pattern: Pattern::Tabby, coat: Coat::Ginger, marking: Coat::Brown, eyes: Eye::Hazel, ears: Ear::Rounded, face: Face::Round, eye_shape: Eyes::Standard }
    }

    pub fn tuxedo() -> Appearance {
        Appearance { pattern: Pattern::Tuxedo, coat: Coat::Charcoal, marking: Coat::Ivory, eyes: Eye::Aqua, ears: Ear::Tall, face: Face::Classic, eye_shape: Eyes::Wide }
    }

    pub fn calico() -> Appearance {
        Appearance { pattern: Pattern::Calico, coat: Coat::Ivory, marking: Coat::Ginger, eyes: Eye::Amber, ears: Ear::Rounded, face: Face::Round, eye_shape: Eyes::Standard }
    }

    pub fn siamese() -> Appearance {
        Appearance { pattern: Pattern::Point, coat: Coat::Cream, marking: Coat::Chocolate, eyes: Eye::Blue, ears: Ear::Tall, face: Face::Narrow, eye_shape: Eyes::Wide }
    }

    /// Built-in preset by id, or the saved custom cat.
    pub fn preset(id: &str, custom: Option<&Appearance>) -> Option<Appearance> {
        match id {
            "black" => Some(Appearance::black()),
            "tabby" => Some(Appearance::tabby()),
            "tuxedo" => Some(Appearance::tuxedo()),
            "calico" => Some(Appearance::calico()),
            "siamese" => Some(Appearance::siamese()),
            "custom" => custom.cloned(),
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    /// The model's JSON → Appearance (Mac BuddyAppearance.fromModel parity).
    pub fn from_model(text: &str) -> Result<Appearance, String> {
        let trimmed = text.trim();
        if trimmed.len() > 4096 {
            return Err(zh_en("生成的外观描述过长，请重试。", "The generated description is too long. Try again."));
        }
        let stripped = trimmed
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();
        let Ok(value) = serde_json::from_str::<Value>(stripped) else {
            return Err(zh_en("模型没有返回有效的描述。 / The model did not return a valid description.", "The model did not return a valid description."));
        };
        if value.get("subject").and_then(Value::as_str) == Some("no_cat") {
            return Err(zh_en("照片里没有找到猫。 / No cat was found in the photo.", "No cat was found in the photo."));
        }
        let allowed = ["subject", "pattern", "coat", "marking", "eyes", "ears", "face", "eyeShape"];
        if let Some(object) = value.as_object() {
            if object.keys().any(|key| !allowed.contains(&key.as_str())) {
                return Err(zh_en("描述包含不受支持的字段。 / The description contains unsupported fields.", "The description contains unsupported fields."));
            }
        }
        let Some(_) = value.get("coat").and_then(Value::as_str) else {
            return Err(zh_en("描述缺少毛色。 / The description is missing the coat color.", "The description is missing the coat color."));
        };
        // Pattern defaults to solid and seeds the preset base for the rest.
        let pattern = value.get("pattern").and_then(Value::as_str).unwrap_or("solid");
        let base = match pattern {
            "tabby" => Appearance::tabby(),
            "tuxedo" => Appearance::tuxedo(),
            "calico" => Appearance::calico(),
            "point" => Appearance::siamese(),
            _ => Appearance::black(),
        };
        let parse = |field: &str, error: &str| -> Result<String, String> {
            value
                .get(field)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| error.to_string())
        };
        let _ = parse; // the serde parse below reports unsupported values
        Ok(Appearance {
            pattern: serde_json::from_value::<Pattern>(json!(pattern)).map_err(|_| zh_en("花纹不受支持。", "The pattern is unsupported."))?,
            coat: serde_json::from_value::<Coat>(value.get("coat").cloned().unwrap_or(json!(format!("{:?}", base.coat).to_lowercase()))).map_err(|_| zh_en("毛色不受支持。", "The coat color is unsupported."))?,
            marking: serde_json::from_value::<Coat>(value.get("marking").cloned().unwrap_or(json!(format!("{:?}", base.marking).to_lowercase()))).map_err(|_| zh_en("斑纹色不受支持。", "The marking color is unsupported."))?,
            eyes: serde_json::from_value::<Eye>(value.get("eyes").cloned().unwrap_or(json!(format!("{:?}", base.eyes).to_lowercase()))).map_err(|_| zh_en("眼睛颜色不受支持。", "The eye color is unsupported."))?,
            ears: serde_json::from_value::<Ear>(value.get("ears").cloned().unwrap_or(json!(format!("{:?}", base.ears).to_lowercase()))).map_err(|_| zh_en("耳型不受支持。", "The ear shape is unsupported."))?,
            face: serde_json::from_value::<Face>(value.get("face").cloned().unwrap_or(json!(format!("{:?}", base.face).to_lowercase()))).map_err(|_| zh_en("脸型不受支持。", "The face shape is unsupported."))?,
            eye_shape: serde_json::from_value::<Eyes>(value.get("eyeShape").cloned().unwrap_or(json!(format!("{:?}", base.eye_shape).to_lowercase()))).map_err(|_| zh_en("眼型不受支持。", "The eye shape is unsupported."))?,
        })
    }
}

/// The vision prompt (Mac KeyBuddyGallery.prompt parity: describe the most
/// prominent cat, return a single JSON document, no prose).
pub const PROMPT_SYSTEM: &str = "You describe cats for a picture-book illustration. Answer with a single JSON object and nothing else. The object has these string fields: pattern (solid | tabby | tuxedo | calico | point), coat (charcoal | slate | silver | ivory | ginger | cream | brown | chocolate), marking (one of the coat colors), eyes (leaf | amber | aqua | blue | hazel), ears (pointed | rounded | tall), face (classic | round | narrow), eyeShape (standard | wide). Do not include prose, images, names, identity, location, or code. If the picture has no cat, answer with {\"subject\":\"no_cat\"}.";
pub const PROMPT_USER: &str = "Describe the fur, markings, eyes, face and ears of the most prominent cat.";

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_cover_the_five_builtin_cats() {
        assert_eq!(Appearance::preset("black", None).unwrap().coat, Coat::Charcoal);
        assert_eq!(Appearance::preset("tabby", None).unwrap().pattern, Pattern::Tabby);
        assert_eq!(Appearance::preset("tuxedo", None).unwrap().eyes, Eye::Aqua);
        assert_eq!(Appearance::preset("calico", None).unwrap().coat, Coat::Ivory);
        assert_eq!(Appearance::preset("siamese", None).unwrap().pattern, Pattern::Point);
        assert!(Appearance::preset("custom", None).is_none());
        assert!(Appearance::preset("mystery", None).is_none());
    }

    #[test]
    fn from_model_accepts_a_full_document() {
        let text = r#"{"pattern":"tabby","coat":"ginger","marking":"brown","eyes":"hazel","ears":"rounded","face":"round","eyeShape":"standard"}"#;
        let appearance = Appearance::from_model(text).unwrap();
        assert_eq!(appearance.coat, Coat::Ginger);
        assert_eq!(appearance.pattern, Pattern::Tabby);
    }

    #[test]
    fn from_model_strips_fences_and_defaults_to_pattern_base() {
        let text = "```json\n{\"pattern\":\"tuxedo\",\"coat\":\"charcoal\"}\n```";
        let appearance = Appearance::from_model(text).unwrap();
        assert_eq!(appearance.pattern, Pattern::Tuxedo);
        assert_eq!(appearance.coat, Coat::Charcoal);
        assert_eq!(appearance.marking, Coat::Ivory, "missing fields inherit the pattern base");
        assert_eq!(appearance.eyes, Eye::Aqua);
    }

    #[test]
    fn from_model_rejects_no_cat_unknown_fields_and_missing_coat() {
        assert!(Appearance::from_model(r#"{"subject":"no_cat"}"#).is_err());
        assert!(Appearance::from_model(r#"{"coat":"ginger","surprise":1}"#).is_err());
        assert!(Appearance::from_model(r#"{"pattern":"solid"}"#).is_err(), "coat is required");
        assert!(Appearance::from_model("not json at all").is_err());
        assert!(Appearance::from_model(&format!("{{\"coat\":\"ginger\",\"pad\":\"{}\"}}", "x".repeat(4200))).is_err());
    }
}
