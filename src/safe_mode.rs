//! Safe mode: a theme and settings compiled into the executable.
//!
//! When the settings file or the chosen theme cannot be loaded, WristRig starts with these
//! instead of failing. Nothing here is read from disk, so a broken install cannot break the
//! fallback as well.

use serde_json::Value;

use crate::config::AppConfig;
use crate::i18n::I18n;
use crate::skin::SkinManifest;
use crate::widgets::store::WidgetStateStore;

/// Theme id that always resolves to the built-in theme, whatever the themes folder holds.
pub const THEME_ID: &str = "safe-mode";

const THEME_JSON: &str = include_str!("skin/safe_mode_theme.json");

/// Why the app is in safe mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// The settings file could not be read; `kept_as` is where the unreadable file was moved.
    Settings { kept_as: Option<String> },
    /// The chosen theme is missing or broken.
    Theme { id: String },
    /// Safe mode was left active by an earlier start and no other theme has been chosen yet.
    StillActive,
}

/// The built-in theme. A unit test guarantees that it parses and renders.
pub fn theme() -> SkinManifest {
    serde_json::from_str(THEME_JSON).expect("built-in safe mode theme is valid")
}

/// Built-in settings: the defaults, shown with the built-in theme.
pub fn settings() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.skin.active = THEME_ID.to_string();
    cfg
}

/// Publish the texts the built-in theme shows in its banner.
pub fn publish(store: &WidgetStateStore, i18n: &I18n, reason: &Reason) {
    let text = match reason {
        Reason::Settings { kept_as: Some(name) } => i18n
            .t("safe.reason_settings_kept", "The settings file could not be read. It was kept as {file}.")
            .replace("{file}", name),
        Reason::Settings { kept_as: None } => {
            i18n.t("safe.reason_settings", "The settings file could not be read.")
        }
        Reason::Theme { id } => i18n
            .t("safe.reason_theme", "The theme \"{theme}\" is missing or broken.")
            .replace("{theme}", id),
        Reason::StillActive => i18n.t("safe.reason_active", "No theme is chosen."),
    };
    store.set("safe_mode", "title", Value::String(i18n.t("safe.title", "SAFE MODE")));
    store.set("safe_mode", "reason", Value::String(text));
    store.set(
        "safe_mode",
        "hint",
        Value::String(i18n.t("safe.hint", "Choose a theme in Settings > Display to leave safe mode.")),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SkinConfig;
    use crate::skin::renderer::NativeSkinRenderer;

    #[test]
    fn the_built_in_theme_parses_renders_and_needs_no_files() {
        let manifest = theme();
        assert_eq!(manifest.id, THEME_ID);
        assert!(!THEME_JSON.contains("\"src\""), "no pictures or fonts from disk");
        assert!(!THEME_JSON.contains("\"fonts\""));
        let store = WidgetStateStore::new();
        publish(&store, &I18n::load(std::path::Path::new("does-not-exist"), "en"), &Reason::Theme { id: "gone".into() });
        let mut renderer = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        let cmds = renderer.render_gpu_commands(&store).2.to_vec();
        let shows = |wanted: &str| {
            cmds.iter().any(|c| matches!(c, crate::skin::d2d::UiDrawCmd::Text { text, .. } if text.contains(wanted)))
        };
        assert!(shows("SAFE MODE"));
        assert!(shows("\"gone\""));
        assert!(shows("Settings"), "the way out is on screen");
    }

    /// `cargo test render_safe_mode_theme -- --ignored` writes `target/safe-mode.png`.
    #[test]
    #[ignore]
    fn render_safe_mode_theme() {
        let store = WidgetStateStore::new();
        store.set("time", "hhmm", Value::String("23:48".into()));
        store.set("time", "seconds", Value::String("07".into()));
        store.set("time", "date_user", Value::String("WED DEC 09".into()));
        publish(&store, &I18n::load(std::path::Path::new("locales"), "en"), &Reason::Theme { id: "my-theme".into() });
        let mut renderer = NativeSkinRenderer::new(theme(), &SkinConfig::default()).expect("renderer");
        let cmds = renderer.render_gpu_commands(&store).2.to_vec();
        let pixels = crate::skin::d2d::render_test_pixels(760, 560, &cmds).expect("render");
        let mut out = image::RgbImage::from_pixel(760, 560, image::Rgb([150, 190, 230]));
        for (x, y, px) in pixels.enumerate_pixels() {
            let under = out.get_pixel(x, y).0;
            let rgb = std::array::from_fn(|c| {
                (px[c] as u16 + (under[c] as u16 * (255 - px[3] as u16) + 127) / 255).min(255) as u8
            });
            out.put_pixel(x, y, image::Rgb(rgb));
        }
        out.save(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/safe-mode.png")).expect("save");
    }

    #[test]
    fn built_in_settings_use_the_built_in_theme() {
        assert_eq!(settings().skin.active, THEME_ID);
    }
}
