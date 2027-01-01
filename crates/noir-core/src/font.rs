//! TrueType Google Sans SemiBold atlas rasterizer (via `swash`) with SDF fallback.
//! Rasterizes printable ASCII (0x20..=0x7E) into a crisp 512x512 R8 alpha atlas with
//! real proportional glyph metrics, curved bowls, and smooth antialiasing.

use crate::xdg::home_dir;
use std::path::PathBuf;
use swash::FontRef;
use swash::scale::{Render, ScaleContext, Source};
use swash::zeno::Format;
use tracing::{info, warn};

pub const FONT_ATLAS_W: u32 = 512;
pub const FONT_ATLAS_H: u32 = 512;
pub const RASTER_PX: f32 = 32.0;

#[derive(Clone, Copy, Debug, Default)]
pub struct GlyphInfo {
    pub uv: [f32; 4],
    /// Normalized to `RASTER_PX` (multiply by `target_size / RASTER_PX`).
    pub width: f32,
    pub height: f32,
    pub left: f32,
    pub top: f32,
    pub advance: f32,
}

pub struct FontAtlas {
    pub width: u32,
    pub height: u32,
    pub is_sdf: bool,
    pub ascent: f32,
    pub pixels: Vec<u8>,
    glyphs: [GlyphInfo; 95],
}

impl FontAtlas {
    pub fn load() -> Self {
        if let Some(atlas) = Self::try_load_google_sans() {
            return atlas;
        }
        warn!("Google Sans SemiBold TTF not found; falling back to embedded SDF atlas");
        Self::fallback_sdf()
    }

    pub fn glyph(&self, ch: char) -> GlyphInfo {
        let code = ch as u32;
        let idx = if (0x20..=0x7E).contains(&code) {
            (code - 0x20) as usize
        } else {
            0
        };
        self.glyphs[idx]
    }

    pub fn measure_width(&self, text: &str, size_px: f32) -> f32 {
        let scale = size_px / RASTER_PX;
        text.chars().map(|ch| self.glyph(ch).advance * scale).sum()
    }

    fn candidate_paths() -> Vec<PathBuf> {
        let home = home_dir();
        vec![
            home.join(".local/share/fonts/Google_Sans/static/GoogleSans-SemiBold.ttf"),
            home.join(".local/share/fonts/Google_Sans/static/GoogleSans_17pt-SemiBold.ttf"),
            home.join(".local/share/fonts/Google_Sans_Code/static/GoogleSansCode-SemiBold.ttf"),
            PathBuf::from("/usr/share/fonts/google-sans/GoogleSans-SemiBold.ttf"),
            PathBuf::from("/usr/share/fonts/noto/NotoSans-SemiBold.ttf"),
            PathBuf::from("/usr/share/fonts/TTF/DejaVuSans-Bold.ttf"),
        ]
    }

    fn try_load_google_sans() -> Option<Self> {
        let path = Self::candidate_paths().into_iter().find(|p| p.is_file())?;
        let data = std::fs::read(&path).ok()?;
        let font = FontRef::from_index(&data, 0)?;
        let metrics = font.metrics(&[]).scale(RASTER_PX);
        let gmetrics = font.glyph_metrics(&[]).scale(RASTER_PX);
        let charmap = font.charmap();
        let mut scale_ctx = ScaleContext::new();
        let mut scaler = scale_ctx.builder(font).size(RASTER_PX).hint(false).build();

        let mut pixels = vec![0u8; (FONT_ATLAS_W * FONT_ATLAS_H) as usize];
        let mut glyphs = [GlyphInfo::default(); 95];
        let (mut cx, mut cy, mut row_h) = (2u32, 2u32, 0u32);
        const PAD: u32 = 2;

        for idx in 0u32..95u32 {
            let ch = (idx + 0x20) as u8 as char;
            let gid = charmap.map(ch);
            let advance = gmetrics.advance_width(gid);

            let rendered = Render::new(&[Source::Outline])
                .format(Format::Alpha)
                .render(&mut scaler, gid);

            let Some(img) = rendered else {
                glyphs[idx as usize] = GlyphInfo {
                    advance,
                    ..Default::default()
                };
                continue;
            };
            let (gw, gh) = (img.placement.width, img.placement.height);
            if gw == 0 || gh == 0 {
                glyphs[idx as usize] = GlyphInfo {
                    advance,
                    ..Default::default()
                };
                continue;
            }
            if cx + gw + PAD >= FONT_ATLAS_W {
                cx = 2;
                cy += row_h + PAD;
                row_h = 0;
            }
            if cy + gh + PAD >= FONT_ATLAS_H {
                break;
            }
            for row in 0..gh {
                let src = (row * gw) as usize;
                let dst = ((cy + row) * FONT_ATLAS_W + cx) as usize;
                pixels[dst..dst + gw as usize].copy_from_slice(&img.data[src..src + gw as usize]);
            }
            let u0 = cx as f32 / FONT_ATLAS_W as f32;
            let v0 = cy as f32 / FONT_ATLAS_H as f32;
            let u1 = (cx + gw) as f32 / FONT_ATLAS_W as f32;
            let v1 = (cy + gh) as f32 / FONT_ATLAS_H as f32;
            glyphs[idx as usize] = GlyphInfo {
                uv: [u0, v0, u1, v1],
                width: gw as f32,
                height: gh as f32,
                left: img.placement.left as f32,
                top: img.placement.top as f32,
                advance,
            };
            cx += gw + PAD;
            row_h = row_h.max(gh);
        }

        info!(font = %path.display(), ascent = metrics.ascent, "Loaded UI TrueType font atlas");
        Some(Self {
            width: FONT_ATLAS_W,
            height: FONT_ATLAS_H,
            is_sdf: false,
            ascent: metrics.ascent,
            pixels,
            glyphs,
        })
    }

    fn fallback_sdf() -> Self {
        const COLS: u32 = 16;
        const CW: u32 = 16;
        const CH: u32 = 24;
        let (aw, ah) = (COLS * CW, 6 * CH);
        let mut pixels = vec![0u8; (aw * ah) as usize];
        let mut glyphs = [GlyphInfo::default(); 95];
        for idx in 0u32..95u32 {
            let cx = (idx % COLS) * CW;
            let cy = (idx / COLS) * CH;
            let bm = fallback_5x7((idx + 0x20) as u8 as char);
            for py in 0..CH {
                for px in 0..CW {
                    let gx = (px as f32 - 2.0) / 12.0 * 5.0;
                    let gy = (py as f32 - 3.0) / 17.5 * 7.0;
                    let inside = gx >= 0.0
                        && gx < 5.0
                        && gy >= 0.0
                        && gy < 7.0
                        && (bm[gy as usize] >> (4 - gx as usize)) & 1 != 0;
                    pixels[((cy + py) * aw + (cx + px)) as usize] = if inside { 255 } else { 0 };
                }
            }
            glyphs[idx as usize] = GlyphInfo {
                uv: [
                    cx as f32 / aw as f32,
                    cy as f32 / ah as f32,
                    (cx + CW) as f32 / aw as f32,
                    (cy + CH) as f32 / ah as f32,
                ],
                width: RASTER_PX * 0.62,
                height: RASTER_PX,
                left: 0.0,
                top: RASTER_PX * 0.85,
                advance: RASTER_PX * 0.56,
            };
        }
        Self {
            width: aw,
            height: ah,
            is_sdf: true,
            ascent: RASTER_PX * 0.85,
            pixels,
            glyphs,
        }
    }
}

fn fallback_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0; 7],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A'..='Z' | 'a'..='z' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        _ => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
    }
}
