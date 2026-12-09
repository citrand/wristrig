//! Visual regression fixture. The backdrop is applied after reading the transparent panel,
//! just as the compositor sees it. WARP makes the Direct2D test independent of an HMD.
use super::*;
use crate::skin::d2d::render_test_pixels;
use image::{Rgb, RgbImage, Rgba, RgbaImage};
use serde_json::json;

const WIDTH: u32 = 284;
const HEIGHT: u32 = 750;

fn label(y: u32, text: &str, ink: &str) -> Value {
    json!({"type":"text","x":16,"y":y,"text":text,"size":14,"color":ink})
}

fn fixture(modern: bool, light: bool) -> SkinManifest {
    let ink = if light { "#263648" } else { "#d9e4ef" };
    let world = if light { "Light world" } else { "Dark world" };
    let heading = format!("{world}  /  {}", if modern { "New" } else { "Previous" });
    let blend = if modern { "add" } else { "normal" };
    let face = if modern { "display" } else { "ui" };
    let mut children = vec![
        json!({"type":"text","x":16,"y":12,"text":heading,"size":22,"color":ink}),
        label(60, "Overlapping light", ink),
        json!({"type":"col","x":28,"y":85,"w":120,"h":51,"card":"#ed3267bf","solid":true,"border":"none","blend":blend}),
        json!({"type":"image","x":94,"y":85,"w":100,"h":51,"src":"light.png","blend":blend}),
        json!({"type":"line","x":40,"y":107,"w":184,"h":4,"thickness":5,"color":"#71ff85a8","blend":blend}),
        json!({"type":"text","x":62,"y":89,"text":"LUX","size":16,"color":"#e0c098","blend":blend}),
        label(155, "Same-colour text halo", ink),
        json!({"type":"text","x":26,"y":188,"text":"AURA","size":43,"color":"#608eff","glow":"#608eff","glow_radius":24}),
        label(257, "Diagonal stroke and partial arc", ink),
        json!({"type":"line","x":36,"y":303,"w":110,"h":25,"dir":"up","color":"#39beb4",
            "thickness":4,"glow":"#19d7c4","glow_radius":15,"cap":if modern {"round"} else {"butt"}}),
        json!({"type":"arc","x":173,"y":281,"w":72,"h":72,"start":-120,"sweep":245,
            "thickness":10,"color":"#4c96f5","blend":blend,"glow":if modern {Some("#4985f5")} else {None},
            "glow_radius":14,"cap":if modern {"round"} else {"butt"}}),
        label(378, "Typeface and tracking", ink),
        json!({"type":"text","x":18,"y":401,"size":27,"text":"Signal 04","font":face,
            "letter_spacing":if modern {3} else {0},"color":ink}),
        json!({"type":"button","x":16,"y":447,"w":122,"h":36,"label":"Status",
            "text_align":"center","text_color":ink,"font":face,"on_click":"noop"}),
        json!({"type":"text","x":148,"y":449,"size":22,"text":"TIGHT","font":face,
            "letter_spacing":if modern {-2} else {0},"color":ink}),
        label(512, "Face preset / floating window", ink),
        label(645, "Embed at 30% background opacity", ink),
    ];
    // Both sides have the same base style. The right side opts into palette overrides.
    let sample = |x, caption| {
        json!({"type":"col","x":x,"y":541,"w":117,"h":75,"card":"surface",
        "radius":8,"solid":true,"children":[
            {"type":"text","x":10,"y":8,"text":caption,"color":"text","size":16},
            {"type":"line","x":10,"y":36,"w":93,"h":2,"color":"accent","thickness":3},
            {"type":"text","x":10,"y":44,"text":"Ink edge","color":"ink_edge","size":13}
        ]})
    };
    children.push(sample(16, "Face"));
    children.push(
        json!({"type":"widget_embed","x":16,"y":676,"w":117,"h":44,"widget_id":"app",
        "solid":!modern}),
    );
    children.push(json!({"type":"widget_embed","x":149,"y":676,"w":117,"h":44,
        "widget_id":"absent","empty_text":"Empty","card":!modern}));
    let palette = if modern {
        json!({"surface":"#16434c","text":"#e2ffeb","ink_edge":"#8be6b0"})
    } else {
        json!({})
    };
    let window = if modern {
        json!({"accent":"#ff9e47","surface":"#432d37","text":"#ffedb2"})
    } else {
        json!({})
    };
    serde_json::from_value(json!({
        "schema_version":3,"id":"sheet","name":"Sheet","version":"1",
        "fonts":{"display":"display.ttf"},"canvas":{"width":WIDTH,"height":HEIGHT},
        "style":{"text_color":"#ebf4ff","muted_color":if modern {ink} else {"#e1eaf4"},"surface_color":"#354865eb","button_bg":"#7292a34d"},
        "colors":{"sky":{"label":"Sky","accent":"#65cbff","palette":palette}},
        "root":{"type":"col","w":WIDTH,"h":HEIGHT,"children":children},
        "windows":{"sample":{"palette":window,"root":sample(149,"Window")}}
    })).unwrap()
}

// Recreate only the retired glow and segmented arc commands for the comparison column.
fn previous_commands(cmds: &[UiDrawCmd]) -> Vec<UiDrawCmd> {
    let mut out = Vec::new();
    for cmd in cmds {
        match cmd {
            UiDrawCmd::Glow { source, radius } => match source.as_ref() {
                UiDrawCmd::Text {
                    text,
                    x,
                    y,
                    size,
                    mono,
                    rgba,
                    ..
                } => {
                    for (reach, strength) in [(1.0, 0.07), (0.62, 0.10), (0.30, 0.16)] {
                        for step in 0..12 {
                            let a = step as f32 * std::f32::consts::TAU / 12.0;
                            out.push(UiDrawCmd::Text {
                                text: text.clone(),
                                x: x + a.cos() * radius * reach,
                                y: y + a.sin() * radius * reach,
                                size: *size,
                                mono: *mono,
                                layout: None,
                                rgba: scale_alpha(*rgba, strength),
                            });
                        }
                    }
                }
                UiDrawCmd::Line {
                    x1,
                    y1,
                    x2,
                    y2,
                    width,
                    rgba,
                    ..
                } => {
                    for (grow, strength) in [(5.0, 0.08), (3.2, 0.13), (1.9, 0.20)] {
                        out.push(UiDrawCmd::Line {
                            x1: *x1,
                            y1: *y1,
                            x2: *x2,
                            y2: *y2,
                            width: width * grow,
                            round: false,
                            rgba: scale_alpha(*rgba, strength),
                        });
                    }
                }
                _ => unreachable!(),
            },
            UiDrawCmd::Arc {
                cx,
                cy,
                r,
                thickness,
                start_deg,
                sweep_deg,
                rgba,
                ..
            } => {
                let count = (sweep_deg.abs() / 6.0).ceil() as usize;
                let point = |i| {
                    let a = (start_deg + sweep_deg * i as f32 / count as f32 - 90.0).to_radians();
                    (cx + r * a.cos(), cy + r * a.sin())
                };
                for i in 0..count {
                    let (x1, y1) = point(i);
                    let (x2, y2) = point(i + 1);
                    out.push(UiDrawCmd::Line {
                        x1,
                        y1,
                        x2,
                        y2,
                        width: *thickness,
                        round: false,
                        rgba: *rgba,
                    });
                }
            }
            other => out.push(other.clone()),
        }
    }
    out
}

#[test]
#[ignore = "writes the Direct2D visual comparison to target/"]
fn render_theme_feature_sheet() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("wristrig-sheet-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    std::fs::copy(
        Path::new(&std::env::var_os("WINDIR").unwrap()).join("Fonts/georgia.ttf"),
        dir.join("display.ttf"),
    )?;
    RgbaImage::from_fn(100, 51, |x, y| {
        let distance =
            (((x as f32 - 49.5) / 49.0).powi(2) + ((y as f32 - 25.0) / 25.0).powi(2)).sqrt();
        Rgba([
            20,
            127,
            255,
            (195.0 * ((1.0 - distance) * 32.0 + 0.5).clamp(0.0, 1.0)) as u8,
        ])
    })
    .save(dir.join("light.png"))?;
    let mut sheet = RgbImage::new(WIDTH * 4, HEIGHT);
    let store = WidgetStateStore::new();
    for col in 0..4 {
        let modern = col % 2 == 1;
        let light = col >= 2;
        let manifest = fixture(modern, light);
        let mut panel = NativeSkinRenderer::new(manifest.clone(), &SkinConfig::default())?;
        panel.set_theme_dir(dir.clone());
        panel.set_backdrop_opacity(0.3);
        let widget = serde_json::from_value(
            json!({"type":"row","w":117,"h":44,"card":"surface","solid":true,
            "align":"center","padding":12,"children":[{"type":"text","text":"Live","color":"muted"}]}),
        )?;
        panel.set_widget_embeds(HashMap::from([(("app".into(), "default".into()), widget)]));
        let mut commands = panel.render_gpu_commands(&store).2.to_vec();
        // A floating renderer gets its own palette. Place its sample in a canvas-sized root
        // so it has the same free-placement coordinates as the face sample.
        let mut def = manifest.windows["sample"].clone();
        def.root = serde_json::from_value(
            json!({"type":"col","w":WIDTH,"h":HEIGHT,"children":[def.root]}),
        )?;
        def.canvas = manifest.canvas.clone();
        let mut window = NativeSkinRenderer::for_floating_window(&manifest, &def, "sky")?;
        commands.extend_from_slice(window.render_gpu_commands(&store).2);
        if !modern {
            commands = previous_commands(&commands);
        }
        let pixels = render_test_pixels(WIDTH, HEIGHT, &commands)?;
        let world = if light {
            [225u16, 230, 236]
        } else {
            [18, 26, 39]
        };
        for (x, y, px) in pixels.enumerate_pixels() {
            let rgb = std::array::from_fn(|c| {
                (px[c] as u16 + (world[c] * (255 - px[3] as u16) + 127) / 255).min(255) as u8
            });
            sheet.put_pixel(WIDTH * col + x, y, Rgb(rgb));
        }
    }
    sheet.save(Path::new(env!("CARGO_MANIFEST_DIR")).join("target/theme-feature-sheet.png"))?;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
