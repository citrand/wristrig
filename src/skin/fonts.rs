//! Private, single-face collections keep theme fonts independent of installed families.
use std::path::{Component, Path};

use ab_glyph::FontVec;
use anyhow::{Context, Result, ensure};

/// How a run of text is set, beyond its font and size.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TextStyle {
    pub spacing: f32,
    pub weight: Option<u16>,
    pub italic: bool,
}

impl TextStyle {
    /// True when the plain cached text formats cannot draw this.
    pub fn needs_layout(&self) -> bool {
        self.spacing != 0.0 || self.weight.is_some() || self.italic
    }
}

pub(super) struct ThemeFont {
    pub metrics: FontVec,
    /// Vertical correction as a fraction of the text size.
    pub shift_y: f32,
    #[cfg(windows)]
    face: native::Face,
}

pub(super) fn load(root: &Path, spec: &super::FontSpec) -> Result<ThemeFont> {
    let relative = spec.file();
    let path = Path::new(relative);
    ensure!(
        path.components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            && !relative.contains(':'),
        "expected a relative font file"
    );
    let root = root.canonicalize()?;
    let path = root.join(path).canonicalize()?;
    ensure!(path.starts_with(&root), "font outside theme");
    let metrics = FontVec::try_from_vec(std::fs::read(&path)?).context("invalid font data")?;
    Ok(ThemeFont {
        metrics,
        shift_y: spec.shift_y(),
        #[cfg(windows)]
        face: native::Face::load(&path, spec.weight())?,
    })
}

#[derive(Debug, Clone)]
pub struct TextLayout {
    #[cfg(windows)]
    pub raw: windows::Win32::Graphics::DirectWrite::IDWriteTextLayout,
    pub width: f32,
}

#[cfg(windows)]
pub(super) use native::layout;

#[cfg(windows)]
mod native {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Graphics::DirectWrite::*,
        core::{Interface, PCWSTR, w},
    };

    pub(super) struct Face {
        collection: IDWriteFontCollection,
        family: Vec<u16>,
        font: IDWriteFont,
    }

    impl Face {
        pub(super) fn load(path: &Path, weight: Option<u16>) -> Result<Self> {
            let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
            unsafe {
                let factory: IDWriteFactory3 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                let file = factory.CreateFontFileReference(PCWSTR(wide.as_ptr()), None)?;
                // ab_glyph selects face zero too, including in a font collection.
                let plain =
                    factory.CreateFontFaceReference(&file, 0, DWRITE_FONT_SIMULATIONS_NONE)?;
                // A variable font is opened at the requested weight; any other font, or an
                // older Windows, keeps its own.
                let varied = weight.and_then(|weight| -> Option<IDWriteFontFaceReference> {
                    let resource = factory.cast::<IDWriteFactory6>().ok()?.CreateFontResource(&file, 0).ok()?;
                    if !resource.HasVariations().as_bool() {
                        return None;
                    }
                    let axis = [DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT, value: weight as f32 }];
                    resource.CreateFontFaceReference(DWRITE_FONT_SIMULATIONS_NONE, &axis).ok()?.cast().ok()
                });
                let face = varied.unwrap_or(plain);
                let builder = factory.CreateFontSetBuilder()?;
                builder.AddFontFaceReference2(&face)?;
                let collection: IDWriteFontCollection = factory
                    .CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?
                    .cast()?;
                let family = collection.GetFontFamily(0)?;
                let font = family.GetFont(0)?;
                let names = family.GetFamilyNames()?;
                let mut family = vec![0; names.GetStringLength(0)? as usize + 1];
                names.GetString(0, &mut family)?;
                Ok(Self {
                    collection,
                    family,
                    font,
                })
            }
        }
    }

    pub(in crate::skin) fn layout(
        custom: Option<&ThemeFont>,
        mono: bool,
        text: &str,
        size: f32,
        text_style: TextStyle,
    ) -> Result<TextLayout> {
        let spacing = text_style.spacing;
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let (family, collection, weight, style, stretch) = match custom {
                Some(theme) => {
                    let face = &theme.face;
                    (
                        PCWSTR(face.family.as_ptr()),
                        Some(&face.collection),
                        face.font.GetWeight(),
                        face.font.GetStyle(),
                        face.font.GetStretch(),
                    )
                }
                None => (
                    if mono { w!("Consolas") } else { w!("Segoe UI") },
                    None,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                ),
            };
            // The node's own weight and slant win; a face that lacks them is simulated.
            let weight = text_style.weight.map_or(weight, |w| DWRITE_FONT_WEIGHT(w.clamp(1, 999) as i32));
            let style = if text_style.italic { DWRITE_FONT_STYLE_ITALIC } else { style };
            let format = factory.CreateTextFormat(
                family,
                collection,
                weight,
                style,
                stretch,
                size.max(1.0),
                w!("ja-JP"),
            )?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let units: Vec<_> = text.encode_utf16().collect();
            let raw = factory.CreateTextLayout(&units, &format, 1_000_000.0, 1_000_000.0)?;
            if spacing != 0.0 && !units.is_empty() {
                let layout: IDWriteTextLayout1 = raw.cast()?;
                // Leave the final shaped cluster at its natural width.
                let mut last = DWRITE_HIT_TEST_METRICS::default();
                let (mut x, mut y) = (0.0, 0.0);
                raw.HitTestTextPosition(units.len() as u32 - 1, false, &mut x, &mut y, &mut last)?;
                if last.textPosition > 0 {
                    layout.SetCharacterSpacing(
                        0.0,
                        spacing,
                        0.0,
                        DWRITE_TEXT_RANGE {
                            startPosition: 0,
                            length: last.textPosition,
                        },
                    )?;
                }
            }
            let mut metrics = DWRITE_TEXT_METRICS::default();
            raw.GetMetrics(&mut metrics)?;
            Ok(TextLayout {
                raw,
                width: metrics.widthIncludingTrailingWhitespace,
            })
        }
    }
}
