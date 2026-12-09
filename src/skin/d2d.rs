//! Direct2D + DirectWrite GPU UI renderer targeting `ID3D11Texture2D` directly.
//!
//! Renders WristRig's declarative Flexbox UI commands (`UiDrawCmd`) directly on the GPU
//! into a premultiplied BGRA8 `ID3D11Texture2D` that is passed straight to OpenVR's
//! `SetOverlayTexture` with 0-byte CPU pixel transfers and crisp DirectWrite typography
//! (including automatic Japanese / CJK font fallback).

use std::collections::HashMap;
use std::ffi::c_void;

use anyhow::{Context, Result};

/// Lightweight GPU-ready drawing command emitted by `NativeSkinRenderer`.
#[derive(Debug, Clone)]
pub enum UiDrawCmd {
    SetAdditive(bool),
    Glow { source: Box<UiDrawCmd>, radius: f32 },
    SoftShadow {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        opacity: f32,
    },
    RoundedCard {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        fill_rgba: [u8; 4],
        stroke_rgba: [u8; 4],
        stroke_width: f32,
        sheen: bool,
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
        fill_rgba: [u8; 4],
    },
    Text {
        text: String,
        x: f32,
        y: f32,
        size: f32,
        mono: bool,
        layout: Option<super::fonts::TextLayout>,
        rgba: [u8; 4],
    },
    Icon {
        name: String,
        x: f32,
        y: f32,
        size: f32,
        rgba: [u8; 4],
    },
    Image {
        path: String,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        opacity: f32,
        fit: ImageFit,
        /// Fill the picture's alpha shape with this colour instead of showing its own colours.
        tint: Option<[u8; 4]>,
        /// Corner radius in pixels; ignored together with `tint`.
        radius: f32,
    },
    Line {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        width: f32,
        round: bool,
        rgba: [u8; 4],
    },
    /// Part of a circle: `start_deg` clockwise from the top, covering `sweep_deg`.
    Arc {
        cx: f32,
        cy: f32,
        r: f32,
        thickness: f32,
        start_deg: f32,
        sweep_deg: f32,
        round: bool,
        rgba: [u8; 4],
    },
    Ring {
        cx: f32,
        cy: f32,
        r: f32,
        thickness: f32,
        progress: f32,
        track_rgba: [u8; 4],
        fill_rgba: [u8; 4],
    },
    ChamferCard {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        cut: f32,
        fill_rgba: [u8; 4],
        stroke_rgba: [u8; 4],
        stroke_width: f32,
    },
    /// Apply a 2D affine transform (`[m11, m12, m21, m22, dx, dy]`, row-vector convention) to
    /// everything drawn until the matching `PopTransform`. Nested transforms combine.
    PushTransform {
        m: [f32; 6],
    },
    PopTransform,
    /// Limit drawing to a rectangle until the matching `PopClip`.
    PushClip {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    },
    PopClip,
}

fn arc_endpoint(cx: f32, cy: f32, radius: f32, degrees: f32) -> (f32, f32) {
    let (sin, cos) = degrees.to_radians().sin_cos();
    (cx + radius * sin, cy - radius * cos)
}

/// How a picture is placed in its box when their proportions differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageFit {
    /// Fill the box exactly, distorting the picture (the original behaviour).
    #[default]
    Stretch,
    /// Fill the box and crop what does not fit, keeping proportions.
    Cover,
    /// Show the whole picture inside the box, keeping proportions.
    Contain,
}

impl ImageFit {
    pub fn parse(name: &str) -> Self {
        match name {
            "cover" => Self::Cover,
            "contain" => Self::Contain,
            _ => Self::Stretch,
        }
    }
}

/// Source rectangle (in picture pixels) and destination rectangle (in canvas pixels), each as
/// `[left, top, right, bottom]`, for drawing a `bw` x `bh` picture into the box `(x, y, w, h)`.
pub fn fit_rects(fit: ImageFit, bw: f32, bh: f32, x: f32, y: f32, w: f32, h: f32) -> ([f32; 4], [f32; 4]) {
    let whole = [0.0, 0.0, bw, bh];
    let boxed = [x, y, x + w, y + h];
    if bw <= 0.0 || bh <= 0.0 || w <= 0.0 || h <= 0.0 {
        return (whole, boxed);
    }
    match fit {
        ImageFit::Stretch => (whole, boxed),
        ImageFit::Cover => {
            // Crop the picture to the box's proportions, centred.
            let box_aspect = w / h;
            let (sw, sh) = if bw / bh > box_aspect { (bh * box_aspect, bh) } else { (bw, bw / box_aspect) };
            let (sx, sy) = ((bw - sw) * 0.5, (bh - sh) * 0.5);
            ([sx, sy, sx + sw, sy + sh], boxed)
        }
        ImageFit::Contain => {
            let scale = (w / bw).min(h / bh);
            let (dw, dh) = (bw * scale, bh * scale);
            let (dx, dy) = (x + (w - dw) * 0.5, y + (h - dh) * 0.5);
            (whole, [dx, dy, dx + dw, dy + dh])
        }
    }
}

/// Decode a PNG or JPEG into premultiplied BGRA, shrunk so neither side exceeds `max_side`
/// (photos straight from a camera would otherwise take hundreds of MB of GPU memory).
pub fn load_picture_bgra(path: &str, max_side: u32) -> Option<(u32, u32, Vec<u8>)> {
    let decoded = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?;
    let decoded = if decoded.width().max(decoded.height()) > max_side {
        decoded.thumbnail(max_side, max_side)
    } else {
        decoded
    };
    let rgba = decoded.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    let mut data = rgba.into_raw();
    for px in data.chunks_exact_mut(4) {
        let a = px[3] as u16;
        let (r, g, b) = (px[0] as u16, px[1] as u16, px[2] as u16);
        px[0] = ((b * a + 127) / 255) as u8;
        px[1] = ((g * a + 127) / 255) as u8;
        px[2] = ((r * a + 127) / 255) as u8;
    }
    Some((w, h, data))
}

/// `a` applied first, then `b` (row-vector 3x2 matrices).
pub fn mul_affine(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

/// Scale by `(sx, sy)` around the point `(px, py)`.
pub fn scale_about(sx: f32, sy: f32, px: f32, py: f32) -> [f32; 6] {
    [sx, 0.0, 0.0, sy, px * (1.0 - sx), py * (1.0 - sy)]
}

#[cfg(target_os = "windows")]
pub struct D2dGpuSurface {
    d3d_device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    d3d_context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    d2d_factory: windows::Win32::Graphics::Direct2D::ID2D1Factory1,
    d2d_context: windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    glow_context: windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    blur: windows::Win32::Graphics::Direct2D::ID2D1Effect,
    round_cap: windows::Win32::Graphics::Direct2D::ID2D1StrokeStyle,
    solid_brush: windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
    dwrite_factory: windows::Win32::Graphics::DirectWrite::IDWriteFactory,
    formats: HashMap<(u8, u32), windows::Win32::Graphics::DirectWrite::IDWriteTextFormat>,
    images: HashMap<String, Option<windows::Win32::Graphics::Direct2D::ID2D1Bitmap>>,
    target_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    retired_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    target_bmp: Option<windows::Win32::Graphics::Direct2D::ID2D1Bitmap1>,
    width: u32,
    height: u32,
}

#[cfg(target_os = "windows")]
impl D2dGpuSurface {
    pub fn new(
        d3d_device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
        d3d_context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    ) -> Result<Self> {
        use windows::Win32::Graphics::DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory,
        };
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        use windows::core::Interface;

        unsafe {
            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .context("D2D1CreateFactory failed")?;
            let dxgi_dev: IDXGIDevice = d3d_device
                .cast()
                .context("ID3D11Device -> IDXGIDevice cast failed")?;
            let d2d_device = d2d_factory
                .CreateDevice(&dxgi_dev)
                .context("ID2D1Factory1::CreateDevice failed")?;
            let d2d_context = d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .context("ID2D1Device::CreateDeviceContext failed")?;
            d2d_context.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            use windows::Win32::Graphics::Direct2D::*;
            let glow_context = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            glow_context.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let blur = d2d_context.CreateEffect(&CLSID_D2D1GaussianBlur)?;
            let round_cap = ID2D1Factory::CreateStrokeStyle(&d2d_factory, &D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, miterLimit: 1.0,
                ..Default::default()
            }, None)?;
            let solid_brush = d2d_context
                .CreateSolidColorBrush(
                    &windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    None,
                )
                .context("CreateSolidColorBrush failed")?;

            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .context("DWriteCreateFactory failed")?;

            Ok(Self {
                d3d_device,
                d3d_context,
                d2d_factory,
                d2d_context,
                glow_context, blur, round_cap,
                solid_brush,
                dwrite_factory,
                formats: HashMap::new(),
                images: HashMap::new(),
                target_tex: None,
                retired_tex: None,
                target_bmp: None,
                width: 0,
                height: 0,
            })
        }
    }

    fn ensure_target(&mut self, width: u32, height: u32) -> Result<()> {
        use windows::Win32::Graphics::Direct2D::Common::{
            D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
        };
        use windows::Win32::Graphics::Direct2D::{
            D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::IDXGISurface;
        use windows::core::Interface;

        let w = width.max(1);
        let h = height.max(1);
        if self.target_tex.is_some() && self.width == w && self.height == h {
            return Ok(());
        }

        unsafe {
            self.d2d_context.SetTarget(None);
            self.target_bmp = None;
            // Keep old ID3D11Texture2D alive until next resize so OpenVR/AMD driver never reads a freed texture.
            self.retired_tex = self.target_tex.take();

            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            self.d3d_device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("D3D11 CreateTexture2D (D2D render target) failed")?;
            let tex = tex.context("D3D11 render target texture null")?;

            let surface: IDXGISurface = tex.cast().context("ID3D11Texture2D -> IDXGISurface failed")?;
            let bmp_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let bmp = self
                .d2d_context
                .CreateBitmapFromDxgiSurface(&surface, Some(&bmp_props))
                .context("CreateBitmapFromDxgiSurface failed")?;

            self.d2d_context.SetTarget(&bmp);
            self.target_tex = Some(tex);
            self.target_bmp = Some(bmp);
            self.width = w;
            self.height = h;
        }
        Ok(())
    }

    fn get_text_format(
        &mut self,
        family_kind: u8,
        size: f32,
    ) -> Result<windows::Win32::Graphics::DirectWrite::IDWriteTextFormat> {
        use windows::Win32::Graphics::DirectWrite::{
            DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_WORD_WRAPPING_NO_WRAP,
        };
        use windows::core::{PCWSTR, w};

        let key = (family_kind, (size * 2.0).round() as u32);
        if let Some(fmt) = self.formats.get(&key) {
            return Ok(fmt.clone());
        }
        let (family, weight): (PCWSTR, _) = match family_kind {
            1 => (w!("Consolas"), DWRITE_FONT_WEIGHT_SEMI_BOLD),
            2 => (w!("Segoe Fluent Icons"), DWRITE_FONT_WEIGHT_NORMAL),
            _ => (w!("Segoe UI"), DWRITE_FONT_WEIGHT_SEMI_BOLD),
        };
        unsafe {
            let fmt = self
                .dwrite_factory
                .CreateTextFormat(
                    family,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size.max(8.0),
                    w!("ja-JP"),
                )
                .context("DirectWrite CreateTextFormat failed")?;
            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            self.formats.insert(key, fmt.clone());
            Ok(fmt)
        }
    }

    fn get_or_load_image(
        &mut self,
        path: &str,
    ) -> Option<windows::Win32::Graphics::Direct2D::ID2D1Bitmap> {
        use windows::Win32::Graphics::Direct2D::Common::{
            D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
        };
        use windows::Win32::Graphics::Direct2D::{D2D1_BITMAP_PROPERTIES, ID2D1RenderTarget};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

        if let Some(cached) = self.images.get(path) {
            return cached.clone();
        }
        // A slideshow walks through many pictures; do not keep every one of them on the GPU.
        if self.images.len() >= 48 {
            self.images.clear();
        }
        let loaded = load_picture_bgra(path, 1280).and_then(|(w, h, bgra)| {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            unsafe {
                ID2D1RenderTarget::CreateBitmap(
                    &self.d2d_context,
                    D2D_SIZE_U {
                        width: w,
                        height: h,
                    },
                    Some(bgra.as_ptr() as *const _),
                    w * 4,
                    &props,
                )
                .ok()
            }
        });
        self.images.insert(path.to_string(), loaded.clone());
        loaded
    }

    fn draw_light(&mut self, dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext, cmd: &UiDrawCmd) -> Result<()> {
        use windows::Win32::Graphics::Direct2D::{*, Common::*};
        let brush = self.solid_brush.clone();
        unsafe {
            match cmd {
                UiDrawCmd::Text {
                    text,
                    x,
                    y,
                    size,
                    mono,
                    layout,
                    rgba,
                } => {
                    if rgba[3] == 0 || text.is_empty() {
                        return Ok(());
                    }
                    if let Some(layout) = layout {
                        brush.SetColor(&rgba_to_d2d(*rgba));
                        let mut origin = D2D1_ELLIPSE::default().point;
                        origin.X = *x;
                        origin.Y = y - size * 0.14;
                        dc.DrawTextLayout(origin, &layout.raw, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
                    } else if let Ok(fmt) = self.get_text_format(if *mono { 1 } else { 0 }, *size) {
                        brush.SetColor(&rgba_to_d2d(*rgba));
                        let utf16: Vec<u16> = text.encode_utf16().collect();
                        let layout_rect = D2D_RECT_F {
                            left: *x,
                            top: y - size * 0.14,
                            right: (self.width as f32).max(x + 2000.0),
                            bottom: y + size * 1.5,
                        };
                        dc.DrawText(
                            &utf16,
                            &fmt,
                            &layout_rect,
                            &brush,
                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                }
                UiDrawCmd::Line { x1, y1, x2, y2, width, round, rgba } => {
                    if rgba[3] > 0 {
                        let mut p0 = D2D1_ELLIPSE::default().point;
                        p0.X = *x1;
                        p0.Y = *y1;
                        let mut p1 = D2D1_ELLIPSE::default().point;
                        p1.X = *x2;
                        p1.Y = *y2;
                        brush.SetColor(&rgba_to_d2d(*rgba));
                        dc.DrawLine(p0, p1, &brush, width.max(0.5), round.then_some(&self.round_cap));
                    }
                }
                UiDrawCmd::Arc { cx, cy, r, thickness, start_deg, sweep_deg, round, rgba } => {
                    let sweep = sweep_deg.clamp(-360.0, 360.0);
                    if rgba[3] == 0 || sweep == 0.0 { return Ok(()); }
                    brush.SetColor(&rgba_to_d2d(*rgba));
                    let stroke = thickness.max(0.5);
                    let mut ellipse = D2D1_ELLIPSE::default();
                    ellipse.point.X = *cx;
                    ellipse.point.Y = *cy;
                    ellipse.radiusX = *r;
                    ellipse.radiusY = *r;
                    if sweep.abs() == 360.0 {
                        dc.DrawEllipse(&ellipse, &brush, stroke, None);
                    } else {
                        let point = |degrees| {
                            let mut pt = ellipse.point;
                            (pt.X, pt.Y) = arc_endpoint(*cx, *cy, *r, degrees);
                            pt
                        };
                        let path = self.d2d_factory.CreatePathGeometry()?;
                        let sink = path.Open()?;
                        sink.BeginFigure(point(*start_deg), D2D1_FIGURE_BEGIN_HOLLOW);
                        sink.AddArc(&D2D1_ARC_SEGMENT {
                            point: point(start_deg + sweep),
                            size: D2D_SIZE_F { width: *r, height: *r },
                            rotationAngle: 0.0,
                            sweepDirection: if sweep > 0.0 { D2D1_SWEEP_DIRECTION_CLOCKWISE } else { D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE },
                            arcSize: if sweep.abs() > 180.0 { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
                        });
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        sink.Close()?;
                        dc.DrawGeometry(&path, &brush, stroke, round.then_some(&self.round_cap));
                    }
                }
                _ => unreachable!("only text, lines and arcs are glow sources"),
            }
        }
        Ok(())
    }

    fn draw_glow(&mut self, source: &UiDrawCmd, radius: f32) -> Result<()> {
        use windows::Win32::Graphics::Direct2D::{*, Common::*};
        unsafe {
            // Record in panel coordinates without the transition transform or clip.
            // Both apply once when the blurred image is composited onto the panel.
            let recorder = self.glow_context.clone();
            let commands = recorder.CreateCommandList()?;
            recorder.SetTarget(&commands);
            recorder.BeginDraw();
            let recorded = self.draw_light(&recorder, source);
            let finished = recorder.EndDraw(None, None);
            recorder.SetTarget(None);
            recorded?;
            finished?;
            commands.Close()?;
            let sigma = radius / 3.0;
            self.blur.SetValue(D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                D2D1_PROPERTY_TYPE_FLOAT, &sigma.to_ne_bytes())?;
            self.blur.SetInput(0, &commands, true);
            let dc = &self.d2d_context;
            // SOURCE_OVER honors the current primitive blend and the effect's local bounds.
            dc.DrawImage(&self.blur.GetOutput()?, None, None, D2D1_INTERPOLATION_MODE_LINEAR,
                D2D1_COMPOSITE_MODE_SOURCE_OVER);
            self.blur.SetInput(0, None, true);
        }
        Ok(())
    }

    /// Execute all `UiDrawCmd` directly on the GPU and return the raw `ID3D11Texture2D*` for OpenVR.
    pub fn render_commands(
        &mut self,
        width: u32,
        height: u32,
        cmds: &[UiDrawCmd],
    ) -> Result<*mut c_void> {
        use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
        use windows::Win32::Graphics::Direct2D::{
            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_ELLIPSE, D2D1_ROUNDED_RECT,
        };
        use windows::core::Interface;

        self.ensure_target(width, height)?;

        unsafe {
            let dc = self.d2d_context.clone();
            let brush = self.solid_brush.clone();
            dc.BeginDraw();
            dc.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
            let mut transforms: Vec<[f32; 6]> = Vec::new();
            let mut open_clips = 0usize;

            let mut result = Ok(());
            for cmd in cmds {
                match cmd {
                    UiDrawCmd::SetAdditive(add) => {
                        use windows::Win32::Graphics::Direct2D::{D2D1_PRIMITIVE_BLEND_ADD, D2D1_PRIMITIVE_BLEND_SOURCE_OVER};
                        dc.SetPrimitiveBlend(if *add { D2D1_PRIMITIVE_BLEND_ADD } else { D2D1_PRIMITIVE_BLEND_SOURCE_OVER });
                    }
                    UiDrawCmd::PushTransform { m } => {
                        let current = transforms.last().copied().unwrap_or(IDENTITY);
                        let combined = mul_affine(*m, current);
                        transforms.push(combined);
                        dc.SetTransform(combined.as_ptr() as *const _);
                    }
                    UiDrawCmd::PopTransform => {
                        transforms.pop();
                        let current = transforms.last().copied().unwrap_or(IDENTITY);
                        dc.SetTransform(current.as_ptr() as *const _);
                    }
                    UiDrawCmd::PushClip { x, y, w, h } => {
                        dc.PushAxisAlignedClip(
                            &D2D_RECT_F {
                                left: *x,
                                top: *y,
                                right: x + w.max(0.0),
                                bottom: y + h.max(0.0),
                            },
                            windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED,
                        );
                        open_clips += 1;
                    }
                    UiDrawCmd::PopClip => {
                        if open_clips > 0 {
                            dc.PopAxisAlignedClip();
                            open_clips -= 1;
                        }
                    }
                    UiDrawCmd::SoftShadow {
                        x,
                        y,
                        w,
                        h,
                        radius,
                        opacity,
                    } => {
                        let layers = [(12.0f32, 8.0f32, 22u8), (5.0, 4.0, 38)];
                        for (spread, offset_y, alpha) in layers {
                            let a = (alpha as f32 / 255.0) * opacity.clamp(0.0, 1.0);
                            if a <= 0.002 {
                                continue;
                            }
                            brush.SetColor(&D2D1_COLOR_F {
                                r: 0.0,
                                g: 0.0,
                                b: 0.0,
                                a,
                            });
                            let rr = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: x - spread,
                                    top: y - spread * 0.5 + offset_y,
                                    right: x + w + spread,
                                    bottom: y + h + spread + offset_y,
                                },
                                radiusX: radius + spread * 0.6,
                                radiusY: radius + spread * 0.6,
                            };
                            dc.FillRoundedRectangle(&rr, &brush);
                        }
                    }
                    UiDrawCmd::RoundedCard {
                        x,
                        y,
                        w,
                        h,
                        radius,
                        fill_rgba,
                        stroke_rgba,
                        stroke_width,
                        sheen,
                    } => {
                        let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
                        let rr = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: *x,
                                top: *y,
                                right: x + w,
                                bottom: y + h,
                            },
                            radiusX: r,
                            radiusY: r,
                        };

                        if fill_rgba[3] > 0 {
                            let c = if *sheen {
                                rgba_to_d2d([
                                    fill_rgba[0].saturating_add(10),
                                    fill_rgba[1].saturating_add(10),
                                    fill_rgba[2].saturating_add(12),
                                    fill_rgba[3],
                                ])
                            } else {
                                rgba_to_d2d(*fill_rgba)
                            };
                            brush.SetColor(&c);
                            dc.FillRoundedRectangle(&rr, &brush);
                        }

                        if *stroke_width > 0.0 && stroke_rgba[3] > 0 {
                            brush.SetColor(&rgba_to_d2d(*stroke_rgba));
                            dc.DrawRoundedRectangle(&rr, &brush, *stroke_width, None);
                        }
                    }
                    UiDrawCmd::Circle {
                        cx,
                        cy,
                        r,
                        fill_rgba,
                    } => {
                        if fill_rgba[3] > 0 {
                            brush.SetColor(&rgba_to_d2d(*fill_rgba));
                            let mut ell = D2D1_ELLIPSE::default();
                            ell.point.X = *cx;
                            ell.point.Y = *cy;
                            ell.radiusX = *r;
                            ell.radiusY = *r;
                            dc.FillEllipse(&ell, &brush);
                        }
                    }
                    UiDrawCmd::Text { .. } | UiDrawCmd::Arc { .. } | UiDrawCmd::Line { .. } => {
                        result = self.draw_light(&dc, cmd);
                        if result.is_err() { break; }
                    }
                    UiDrawCmd::Glow { source, radius } => {
                        result = self.draw_glow(source, *radius);
                        if result.is_err() { break; }
                    }
                    UiDrawCmd::Icon {
                        name,
                        x,
                        y,
                        size,
                        rgba,
                    } => {
                        if rgba[3] == 0 {
                            continue;
                        }
                        if let Ok(fmt) = self.get_text_format(2, *size) {
                            brush.SetColor(&rgba_to_d2d(*rgba));
                            let glyph = icon_name_to_fluent_glyph(name);
                            let utf16 = [glyph as u16];
                            let layout_rect = D2D_RECT_F {
                                left: *x,
                                top: *y,
                                right: x + size * 1.4,
                                bottom: y + size * 1.4,
                            };
                            dc.DrawText(
                                &utf16,
                                &fmt,
                                &layout_rect,
                                &brush,
                                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                            );
                        }
                    }
                    UiDrawCmd::Image {
                        path,
                        x,
                        y,
                        w,
                        h,
                        opacity,
                        fit,
                        tint,
                        radius,
                    } => {
                        if *opacity <= 0.01 {
                            continue;
                        }
                        if let Some(bmp) = self.get_or_load_image(path) {
                            let size = bmp.GetSize();
                            let (s, d) = fit_rects(*fit, size.width, size.height, *x, *y, *w, *h);
                            let src = D2D_RECT_F { left: s[0], top: s[1], right: s[2], bottom: s[3] };
                            let dst = D2D_RECT_F { left: d[0], top: d[1], right: d[2], bottom: d[3] };
                            if let Some(tint) = tint {
                                // The picture's alpha is the stencil, the brush the ink.
                                use windows::Win32::Graphics::Direct2D::{
                                    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                                    D2D1_OPACITY_MASK_CONTENT_GRAPHICS,
                                };
                                let mut ink = *tint;
                                ink[3] = (ink[3] as f32 * opacity.clamp(0.0, 1.0)).round() as u8;
                                brush.SetColor(&rgba_to_d2d(ink));
                                dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
                                windows::Win32::Graphics::Direct2D::ID2D1RenderTarget::FillOpacityMask(
                                    &dc,
                                    &bmp,
                                    &brush,
                                    D2D1_OPACITY_MASK_CONTENT_GRAPHICS,
                                    Some(&dst),
                                    Some(&src),
                                );
                                dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                                continue;
                            }
                            if *radius > 0.5 {
                                // A bitmap brush stretched onto the box fills a rounded rectangle.
                                use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;
                                if let Ok(picture) = ID2D1RenderTarget::CreateBitmapBrush(&dc, &bmp, None, None) {
                                    let sx = (d[2] - d[0]) / (s[2] - s[0]).max(1.0);
                                    let sy = (d[3] - d[1]) / (s[3] - s[1]).max(1.0);
                                    let m = [sx, 0.0, 0.0, sy, d[0] - s[0] * sx, d[1] - s[1] * sy];
                                    picture.SetTransform(m.as_ptr() as *const _);
                                    picture.SetOpacity(opacity.clamp(0.0, 1.0));
                                    let r = radius.min((d[2] - d[0]).min(d[3] - d[1]) * 0.5);
                                    let rounded = D2D1_ROUNDED_RECT { rect: dst, radiusX: r, radiusY: r };
                                    dc.FillRoundedRectangle(&rounded, &picture);
                                    continue;
                                }
                            }
                            windows::Win32::Graphics::Direct2D::ID2D1RenderTarget::DrawBitmap(
                                &dc,
                                &bmp,
                                Some(&dst),
                                opacity.clamp(0.0, 1.0),
                                windows::Win32::Graphics::Direct2D::D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                Some(&src),
                            );
                        }
                    }
                    UiDrawCmd::Ring {
                        cx,
                        cy,
                        r,
                        thickness,
                        progress,
                        track_rgba,
                        fill_rgba,
                    } => {
                        let radius = r.max(2.0);
                        let stroke = thickness.max(1.0);
                        if track_rgba[3] > 0 {
                            let mut ellipse = D2D1_ELLIPSE::default();
                            ellipse.point.X = *cx;
                            ellipse.point.Y = *cy;
                            ellipse.radiusX = radius;
                            ellipse.radiusY = radius;
                            brush.SetColor(&rgba_to_d2d(*track_rgba));
                            dc.DrawEllipse(&ellipse, &brush, stroke, None);
                        }
                        let frac = progress.clamp(0.0, 1.0);
                        if fill_rgba[3] > 0 && frac > 0.005 {
                            brush.SetColor(&rgba_to_d2d(*fill_rgba));
                            let segs = ((frac * 48.0).ceil() as usize).max(4);
                            let start_a = -std::f32::consts::FRAC_PI_2;
                            let total_a = frac * std::f32::consts::TAU;
                            for i in 0..segs {
                                let a0 = start_a + total_a * (i as f32 / segs as f32);
                                let a1 = start_a + total_a * ((i + 1) as f32 / segs as f32);
                                let mut p0 = D2D1_ELLIPSE::default().point;
                                p0.X = cx + radius * a0.cos();
                                p0.Y = cy + radius * a0.sin();
                                let mut p1 = D2D1_ELLIPSE::default().point;
                                p1.X = cx + radius * a1.cos();
                                p1.Y = cy + radius * a1.sin();
                                dc.DrawLine(p0, p1, &brush, stroke, None);
                            }
                        }
                    }
                    UiDrawCmd::ChamferCard {
                        x,
                        y,
                        w,
                        h,
                        cut,
                        fill_rgba,
                        stroke_rgba,
                        stroke_width,
                    } => {
                        let c = cut.clamp(0.0, (w.min(*h) * 0.45).max(0.0));
                        if let Ok(geo) = self.d2d_factory.CreatePathGeometry() {
                            if let Ok(sink) = geo.Open() {
                                use windows::Win32::Graphics::Direct2D::Common::{
                                    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED,
                                };
                                let pt = |px: f32, py: f32| {
                                    let mut p = D2D1_ELLIPSE::default().point;
                                    p.X = px;
                                    p.Y = py;
                                    p
                                };
                                sink.BeginFigure(pt(x + c, *y), D2D1_FIGURE_BEGIN_FILLED);
                                sink.AddLine(pt(x + w - c, *y));
                                sink.AddLine(pt(x + w, y + c));
                                sink.AddLine(pt(x + w, y + h - c));
                                sink.AddLine(pt(x + w - c, y + h));
                                sink.AddLine(pt(x + c, y + h));
                                sink.AddLine(pt(*x, y + h - c));
                                sink.AddLine(pt(*x, y + c));
                                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                                let _ = sink.Close();
                                if fill_rgba[3] > 0 {
                                    brush.SetColor(&rgba_to_d2d(*fill_rgba));
                                    dc.FillGeometry(&geo, &brush, None);
                                }
                                if stroke_rgba[3] > 0 && *stroke_width > 0.0 {
                                    brush.SetColor(&rgba_to_d2d(*stroke_rgba));
                                    dc.DrawGeometry(&geo, &brush, *stroke_width, None);
                                }
                            }
                        }
                    }
                }
            }

            // Leave nothing behind for the next frame if a command list was unbalanced.
            for _ in 0..open_clips {
                dc.PopAxisAlignedClip();
            }
            dc.SetTransform(IDENTITY.as_ptr() as *const _);
            dc.SetPrimitiveBlend(windows::Win32::Graphics::Direct2D::D2D1_PRIMITIVE_BLEND_SOURCE_OVER);

            dc.EndDraw(None, None)
                .context("ID2D1DeviceContext::EndDraw failed")?;
            result?;
            self.d3d_context.Flush();
        }

        let tex = self.target_tex.as_ref().context("D2D target texture missing")?;
        Ok(tex.as_raw())
    }
}

#[cfg(target_os = "windows")]
fn icon_name_to_fluent_glyph(name: &str) -> char {
    match name.to_ascii_lowercase().as_str() {
        "keyboard" | "keys" => '\u{E765}',
        "monitor" | "desktop" | "window" | "screen" => '\u{E7F4}',
        "image" | "gallery" | "photo" | "picture" => '\u{EB9F}',
        "music" | "audio" | "media" => '\u{E8D6}',
        "mic" | "microphone" => '\u{E720}',
        "camera" => '\u{E722}',
        "bell" | "notification" | "notifications" => '\u{EA8F}',
        "settings" | "gear" => '\u{E713}',
        "globe" | "browser" | "web" => '\u{E774}',
        "gamepad" | "game" => '\u{E7FC}',
        "clock" | "timer" => '\u{E823}',
        "terminal" | "console" => '\u{E756}',
        _ => '\u{E74C}',
    }
}

#[cfg(target_os = "windows")]
fn rgba_to_d2d(rgba: [u8; 4]) -> windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
    windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F {
        r: rgba[0] as f32 / 255.0,
        g: rgba[1] as f32 / 255.0,
        b: rgba[2] as f32 / 255.0,
        a: rgba[3] as f32 / 255.0,
    }
}

/// Read back the real panel texture, retaining its premultiplied alpha for pixel tests.
#[cfg(all(test, windows))]
pub(crate) fn render_test_pixels(w: u32, h: u32, cmds: &[UiDrawCmd]) -> Result<image::RgbaImage> {
    use windows::Win32::Graphics::{Direct3D::*, Direct3D11::*};
    unsafe {
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_WARP, Default::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
        let device = device.context("missing WARP device")?;
        let context = context.context("missing WARP context")?;
        let mut panel = D2dGpuSurface::new(device.clone(), context.clone())?;
        panel.render_commands(w, h, cmds)?;
        let tex = panel.target_tex.as_ref().unwrap();
        let mut desc = Default::default();
        tex.GetDesc(&mut desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.BindFlags = 0;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.context("missing readback texture")?;
        context.CopyResource(&staging, tex);
        let mut mapped = Default::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let pixels = image::RgbaImage::from_fn(w, h, |x, y| {
            let offset = y as usize * mapped.RowPitch as usize + x as usize * 4;
            let bgra = std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(offset), 4);
            image::Rgba([bgra[2], bgra[1], bgra[0], bgra[3]])
        });
        context.Unmap(&staging, 0);
        Ok(pixels)
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn additive_pixels_and_blurred_caps_on_clear_texture() {
        let line = |y, color| UiDrawCmd::Line {
            x1: 20.0, x2: 68.0, y1: y, y2: y, width: 6.0, round: false, rgba: color,
        };
        let cmds = [UiDrawCmd::SetAdditive(true), line(12.0, [255, 0, 0, 90]),
            line(12.0, [0, 255, 0, 100]), UiDrawCmd::SetAdditive(false),
            UiDrawCmd::Glow { source: Box::new(line(40.0, [255; 4])), radius: 15.0 }];
        let pixels = render_test_pixels(90, 60, &cmds).unwrap();
        assert_eq!(pixels.get_pixel(30, 12).0, [90, 100, 0, 190]);
        assert_eq!(pixels.get_pixel(0, 0).0, [0; 4]);
        assert!(pixels.get_pixel(17, 40)[3] > 0, "halo extends beyond butt cap");
        let profile: Vec<_> = (41..51).map(|y| pixels.get_pixel(35, y)[3]).collect();
        assert!(profile.windows(2).all(|pair| pair[0] > pair[1]), "{profile:?}");
    }

    #[cfg(windows)]
    #[test]
    fn signed_arcs_have_continuous_ink_and_distinct_caps() {
        let arc = |cx, round| UiDrawCmd::Arc {
            cx, cy: 30.0, r: 18.0, thickness: 8.0, start_deg: 0.0, sweep_deg: -270.0, round, rgba: [255; 4],
        };
        let pixels = render_test_pixels(116, 60, &[arc(28.0, false), arc(86.0, true)]).unwrap();
        for deg in (2..269).step_by(3) {
            let (x, y) = arc_endpoint(28.0, 30.0, 18.0, -(deg as f32));
            assert!(pixels.get_pixel(x as u32, y as u32)[3] > 245, "gap at {deg} degrees");
        }
        assert_eq!(pixels.get_pixel(30, 12)[3], 0);
        assert!(pixels.get_pixel(88, 12)[3] > 230);
        assert_eq!(pixels.get_pixel(99, 17)[3], 0, "the omitted quarter is clear");
    }

    #[test]
    fn cover_crops_the_picture_and_contain_shrinks_the_box() {
        // A 400x200 landscape picture in a 100x100 square.
        let (src, dst) = fit_rects(ImageFit::Cover, 400.0, 200.0, 10.0, 20.0, 100.0, 100.0);
        assert_eq!(src, [100.0, 0.0, 300.0, 200.0], "middle square of the picture");
        assert_eq!(dst, [10.0, 20.0, 110.0, 120.0], "whole box");

        let (src, dst) = fit_rects(ImageFit::Contain, 400.0, 200.0, 10.0, 20.0, 100.0, 100.0);
        assert_eq!(src, [0.0, 0.0, 400.0, 200.0], "whole picture");
        assert_eq!(dst, [10.0, 45.0, 110.0, 95.0], "letterboxed, centred");

        let (src, dst) = fit_rects(ImageFit::Stretch, 400.0, 200.0, 10.0, 20.0, 100.0, 100.0);
        assert_eq!((src, dst), ([0.0, 0.0, 400.0, 200.0], [10.0, 20.0, 110.0, 120.0]));
    }

    #[test]
    fn jpeg_and_png_decode_to_premultiplied_bgra_and_big_photos_shrink() {
        let dir = std::env::temp_dir().join(format!("wristrig-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // A wide red JPEG, larger than the size cap.
        let jpg = dir.join("photo.jpg");
        image::RgbImage::from_pixel(2000, 1000, image::Rgb([255, 0, 0])).save(&jpg).unwrap();
        let (w, h, data) = load_picture_bgra(jpg.to_str().unwrap(), 1280).expect("jpeg decodes");
        assert_eq!((w, h), (1280, 640));
        assert!(data[2] > 240 && data[0] < 20 && data[3] == 255, "BGRA order: {:?}", &data[..4]);

        // A half-transparent white PNG comes out premultiplied.
        let png = dir.join("glass.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 255, 255, 128])).save(&png).unwrap();
        let (_, _, data) = load_picture_bgra(png.to_str().unwrap(), 1280).expect("png decodes");
        assert_eq!(&data[..4], &[128, 128, 128, 128]);

        assert!(load_picture_bgra(dir.join("missing.png").to_str().unwrap(), 1280).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
