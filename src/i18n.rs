//! Lightweight JSON-based internationalization (`locales/<lang>.json`) with OS language auto-detection.
//!
//! DirectWrite automatically resolves OS system fonts for all scripts (Japanese, Korean, Chinese,
//! Cyrillic, etc.) without bundling font binaries inside WristRig.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct I18n {
    pub active_lang: String,
    strings: HashMap<String, String>,
}

/// The language code in effect for a configured value (`auto` or empty follows the OS).
pub fn resolve_language(configured: &str) -> String {
    if configured.eq_ignore_ascii_case("auto") || configured.trim().is_empty() {
        detect_os_language()
    } else {
        configured.trim().to_ascii_lowercase()
    }
}

impl I18n {
    /// Load `locales/en.json` as fallback and overlay `locales/<resolved>.json`.
    pub fn load(locales_root: &Path, configured: &str) -> Self {
        let resolved = resolve_language(configured);

        let mut strings = load_locale_map(&locales_root.join("en.json")).unwrap_or_default();
        if resolved != "en" {
            if let Some(overlay) = load_locale_map(&locales_root.join(format!("{resolved}.json"))) {
                strings.extend(overlay);
            }
        }

        Self {
            active_lang: resolved,
            strings,
        }
    }

    /// Translate a key, falling back to `fallback` if missing.
    pub fn t(&self, key: &str, fallback: &str) -> String {
        self.strings
            .get(key)
            .cloned()
            .unwrap_or_else(|| fallback.to_string())
    }

    /// List selectable language codes (`"auto"` + discovered `locales/*.json`).
    pub fn list_available(locales_root: &Path) -> Vec<String> {
        let mut codes = Vec::new();
        if let Ok(entries) = fs::read_dir(locales_root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("json") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        codes.push(stem.to_ascii_lowercase());
                    }
                }
            }
        }
        codes.sort();
        codes.dedup();
        let mut out = vec!["auto".to_string()];
        out.extend(codes);
        out
    }
}

fn load_locale_map(path: &Path) -> Option<HashMap<String, String>> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<HashMap<String, String>>(&raw).ok()
}

/// Detect the user's Windows OS display language via `GetUserDefaultUILanguage`.
#[cfg(target_os = "windows")]
pub fn detect_os_language() -> String {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    let primary = lang_id & 0x03FF;
    match primary {
        0x11 => "ja".to_string(),
        0x12 => "ko".to_string(),
        0x04 => "zh-cn".to_string(),
        _ => "en".to_string(),
    }
}

#[cfg(not(target_os = "windows"))]
pub fn detect_os_language() -> String {
    "en".to_string()
}
