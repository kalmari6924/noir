//! Unified Diegetic Flat UI Composer rendered with Google Sans SemiBold (via `swash`).
//! - Centered 760x520 Control Center (`Alt+S`) with click-outside-to-dismiss, switches, and steppers
//! - Wide Capture HUD dock with Region/Screen, Shot/Record, Cursor, and HUD toggles
//! - Hides compositor bar in fullscreen (unless Settings or Capture HUD is open)
//! - Non-recursive damage overlay rings (inset cleanly so edges never smear or stick)

use bytemuck::{Pod, Zeroable};
use glam::Vec2;
use noir_core::config::{NoirConfig, ThemeMode};
use noir_core::damage::{DamageRect, Extent2D};
use noir_core::font::{FontAtlas, RASTER_PX};
use noir_gpu::LatencyStats;

pub const KIND_RECT: u32 = 0;
pub const KIND_DIAMOND: u32 = 2;
pub const KIND_GLYPH: u32 = 3;
pub const KIND_RING: u32 = 4;
pub const KIND_CUTOUT: u32 = 5;
pub const KIND_ICON: u32 = 6;

pub const ICON_GEAR: f32 = 0.0;
pub const ICON_CAMERA: f32 = 1.0;
pub const ICON_RECORD: f32 = 2.0;
pub const ICON_CLOSE: f32 = 3.0;
pub const ICON_SAVE: f32 = 5.0;
pub const ICON_PAUSE: f32 = 6.0;
pub const ICON_PLAY: f32 = 7.0;
pub const ICON_STOP: f32 = 8.0;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct UiInstance {
    pub rect: [f32; 4],
    pub uv: [f32; 4],
    pub color: [f32; 4],
    pub border_col: [f32; 4],
    pub params: [f32; 4],
    pub kind: u32,
    pub _pad: [u32; 3],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureScope {
    Region,
    Screen,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureKind {
    Shot,
    Video,
}

#[derive(Clone, Copy, Debug)]
pub enum RegionDrag {
    None,
    PendingNew { origin: Vec2 },
    Creating { origin: Vec2 },
    Moving { grab_offset: Vec2, size: Vec2 },
    Resizing { anchor: Vec2 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UiAction {
    None,
    ToggleTheme,
    CyclePresentMode,
    CycleReflex,
    ToggleVrr,
    ToggleTilt,
    ToggleDamageOverlay,
    ToggleIncremental,
    ToggleCursorInCapture,
    ToggleHudInCapture,
    AdjustCornerRadius(f32),
    AdjustMaxTilt(f32),
    AdjustCaptureFps(i32),
    CycleFocusedLayer,
    SaveConfig,
    CloseSettings,
    CaptureSetScope(CaptureScope),
    CaptureSetKind(CaptureKind),
    CaptureExecute,
    CaptureClose,
    RecTogglePause,
    RecStop,
}

struct HitBox {
    rect: [f32; 4],
    action: UiAction,
}

pub struct UiState {
    pub settings_open: bool,
    pub capture_open: bool,
    pub capture_scope: CaptureScope,
    pub capture_kind: CaptureKind,
    pub drag_start: Option<Vec2>,
    pub drag_end: Option<Vec2>,
    pub region_drag: RegionDrag,
    pub toast: Option<(String, std::time::Instant)>,
    hits: Vec<HitBox>,
    last_overlay_bounds: Vec<DamageRect>,
    pub dirty: bool,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            settings_open: false,
            capture_open: false,
            capture_scope: CaptureScope::Region,
            capture_kind: CaptureKind::Shot,
            drag_start: None,
            drag_end: None,
            region_drag: RegionDrag::None,
            toast: None,
            hits: Vec::new(),
            last_overlay_bounds: Vec::new(),
            dirty: true,
        }
    }
}

impl UiState {
    pub fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), std::time::Instant::now()));
        self.dirty = true;
    }
    pub fn expire_toast(&mut self) -> bool {
        if let Some((_, at)) = &self.toast
            && at.elapsed().as_secs_f32() > 2.6
        {
            self.toast = None;
            self.dirty = true;
            return true;
        }
        false
    }
    pub fn selection_rect(&self) -> Option<[f32; 4]> {
        let (a, b) = (self.drag_start?, self.drag_end?);
        let (x0, y0, x1, y1) = (a.x.min(b.x), a.y.min(b.y), a.x.max(b.x), a.y.max(b.y));
        (x1 - x0 >= 8.0 && y1 - y0 >= 8.0).then_some([x0, y0, x1, y1])
    }
    pub fn hit_test(&self, pt: Vec2) -> UiAction {
        for h in self.hits.iter().rev() {
            let [x, y, w, ht] = h.rect;
            if pt.x >= x && pt.x <= x + w && pt.y >= y && pt.y <= y + ht {
                return h.action;
            }
        }
        UiAction::None
    }
    pub fn take_previous_bounds(&mut self) -> Vec<DamageRect> {
        std::mem::take(&mut self.last_overlay_bounds)
    }

    pub fn update_region_drag(&mut self, cursor: Vec2, screen: Vec2) {
        let clamped = cursor.clamp(Vec2::ZERO, screen);
        match self.region_drag {
            RegionDrag::None => {}
            RegionDrag::PendingNew { origin } => {
                if (clamped - origin).length() >= 6.0 {
                    self.capture_scope = CaptureScope::Region;
                    self.drag_start = Some(origin);
                    self.drag_end = Some(clamped);
                    self.region_drag = RegionDrag::Creating { origin };
                    self.dirty = true;
                }
            }
            RegionDrag::Creating { origin } => {
                self.drag_start = Some(origin);
                self.drag_end = Some(clamped);
                self.dirty = true;
            }
            RegionDrag::Moving { grab_offset, size } => {
                let max_x = (screen.x - size.x).max(0.0);
                let max_y = (screen.y - size.y).max(0.0);
                let tl = Vec2::new(
                    (clamped.x - grab_offset.x).clamp(0.0, max_x),
                    (clamped.y - grab_offset.y).clamp(0.0, max_y),
                );
                self.drag_start = Some(tl);
                self.drag_end = Some(tl + size);
                self.dirty = true;
            }
            RegionDrag::Resizing { anchor } => {
                self.drag_start = Some(anchor);
                self.drag_end = Some(clamped);
                self.dirty = true;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build(
        &mut self,
        screen: Vec2,
        cfg: &NoirConfig,
        font: &FontAtlas,
        stats: LatencyStats,
        active_ws: u8,
        shortcut_count: usize,
        rec_state: Option<(bool, u64)>,
        focused_layer: &str,
        hide_bar: bool,
        resize_hint: Option<[f32; 4]>,
        damage_preview: &[DamageRect],
    ) -> (Vec<UiInstance>, Vec<DamageRect>) {
        self.hits.clear();
        let mut out = Vec::with_capacity(896);
        let mut bounds = Vec::new();
        let vp = Extent2D::new(screen.x as u32, screen.y as u32);
        let dark = cfg.theme == ThemeMode::Dark;

        let (lime, ink) = ([1.0, 0.0, 0.0, 1.0], [0.075, 0.082, 0.106, 1.0]);
        let card_bg = if dark {
            [0.105, 0.114, 0.145, 0.98]
        } else {
            [0.985, 0.988, 0.996, 0.99]
        };
        let card_txt = if dark { [0.95, 0.96, 0.98, 1.0] } else { ink };
        let muted_txt = if dark {
            [0.58, 0.62, 0.70, 1.0]
        } else {
            [0.40, 0.43, 0.50, 1.0]
        };
        let pill_bg = if dark {
            [0.17, 0.185, 0.23, 1.0]
        } else {
            [0.92, 0.93, 0.97, 1.0]
        };
        let (violet, amber, crimson, white) = (
            [0.584, 0.349, 0.988, 1.0],
            [1.0, 0.745, 0.055, 1.0],
            [0.98, 0.23, 0.28, 1.0],
            [0.99, 0.99, 1.0, 1.0],
        );

        // Inset damage debug rings; never push back into `bounds` to prevent self-sustaining redraws.
        if cfg.display.show_damage_overlay {
            for r in damage_preview {
                let x = r.x as f32 + 1.5;
                let y = r.y as f32 + 1.5;
                let w = (r.width as f32 - 3.0).max(1.0);
                let h = (r.height as f32 - 3.0).max(1.0);
                out.push(ring([x, y, w, h], 4.0, 2.0, [0.98, 0.23, 0.28, 0.85]));
            }
        }

        if cfg.display.show_telemetry && !hide_bar {
            let (px, py, pw, ph) = (18.0, 16.0, 344.0, 38.0);
            out.push(rrect([px, py, pw, ph], 19.0, 0.0, [0.0; 4], ink));
            bounds.push(DamageRect::from_f32_bounds(
                px,
                py,
                px + pw,
                py + ph,
                4.0,
                vp,
            ));
            out.push(rrect(
                [px + 6.0, py + 6.0, 26.0, 26.0],
                13.0,
                0.0,
                [0.0; 4],
                lime,
            ));
            push_text_centered(
                &mut out,
                font,
                &format!("{active_ws}"),
                px + 19.0,
                py + 19.0,
                14.0,
                ink,
            );
            let lat_label = if stats.fps <= 0.05 {
                String::from("0 FPS  ·  idle")
            } else if stats.reflex_active && stats.total_latency_ms > 0.05 {
                format!("{:.0} FPS  ·  {:.1} ms", stats.fps, stats.total_latency_ms)
            } else {
                format!("{:.0} FPS  ·  {:.1} ms", stats.fps, stats.frame_ms)
            };
            push_text(
                &mut out,
                font,
                &lat_label,
                px + 44.0,
                py + 19.0,
                13.5,
                white,
            );
            push_text(
                &mut out,
                font,
                &format!("K:{shortcut_count}"),
                px + pw - 74.0,
                py + 19.0,
                12.5,
                amber,
            );
            out.push(icon(
                [px + pw - 32.0, py + 10.0, 18.0, 18.0],
                ICON_GEAR,
                white,
            ));
            self.hits.push(HitBox {
                rect: [px + pw - 40.0, py, 40.0, ph],
                action: UiAction::CloseSettings,
            });
        }

        if let Some([wx, wy, ww, wh]) = resize_hint {
            push_dim_pill(&mut out, &mut bounds, font, vp, wx, wy, ww, wh, ink, lime);
        }

        if let Some((paused, elapsed_s)) = rec_state {
            let (rw, rh) = (212.0, 42.0);
            let (rx, ry) = (screen.x - rw - 18.0, 16.0);
            bounds.push(DamageRect::from_f32_bounds(
                rx,
                ry,
                rx + rw,
                ry + rh,
                6.0,
                vp,
            ));
            out.push(rrect(
                [rx, ry, rw, rh],
                21.0,
                1.5,
                if paused { amber } else { crimson },
                ink,
            ));
            out.push(icon(
                [rx + 14.0, ry + 13.0, 16.0, 16.0],
                ICON_RECORD,
                if paused { amber } else { crimson },
            ));
            push_text(
                &mut out,
                font,
                &format!("{:02}:{:02}", elapsed_s / 60, elapsed_s % 60),
                rx + 38.0,
                ry + 21.0,
                14.0,
                white,
            );
            let pause_btn = [rx + rw - 82.0, ry + 6.0, 34.0, 30.0];
            out.push(rrect(
                pause_btn,
                15.0,
                0.0,
                [0.0; 4],
                [0.20, 0.22, 0.28, 1.0],
            ));
            out.push(icon(
                [pause_btn[0] + 10.0, pause_btn[1] + 8.0, 14.0, 14.0],
                if paused { ICON_PLAY } else { ICON_PAUSE },
                white,
            ));
            self.hits.push(HitBox {
                rect: pause_btn,
                action: UiAction::RecTogglePause,
            });
            let stop_btn = [rx + rw - 42.0, ry + 6.0, 34.0, 30.0];
            out.push(rrect(stop_btn, 15.0, 0.0, [0.0; 4], crimson));
            out.push(icon(
                [stop_btn[0] + 10.0, stop_btn[1] + 8.0, 14.0, 14.0],
                ICON_STOP,
                white,
            ));
            self.hits.push(HitBox {
                rect: stop_btn,
                action: UiAction::RecStop,
            });
        }

        if let Some((ref msg, _)) = self.toast {
            let tw = font.measure_width(msg, 13.5) + 46.0;
            let (tx, ty) = ((screen.x - tw) * 0.5, 16.0);
            out.push(rrect([tx, ty, tw, 38.0], 19.0, 1.5, lime, ink));
            out.push(diamond([tx + 14.0, ty + 14.0, 10.0, 10.0], lime));
            push_text(&mut out, font, msg, tx + 31.0, ty + 19.0, 13.5, white);
            bounds.push(DamageRect::from_f32_bounds(
                tx,
                ty,
                tx + tw,
                ty + 38.0,
                6.0,
                vp,
            ));
        }

        if self.settings_open {
            bounds.push(DamageRect::full(vp));
            // Fullscreen scrim — clicking outside the card dismisses Settings.
            out.push(rrect(
                [0.0, 0.0, screen.x, screen.y],
                0.0,
                0.0,
                [0.0; 4],
                [0.04, 0.05, 0.08, 0.42],
            ));
            self.hits.push(HitBox {
                rect: [0.0, 0.0, screen.x, screen.y],
                action: UiAction::CloseSettings,
            });

            let (cw, ch) = (760.0, 520.0);
            let (cx, cy) = ((screen.x - cw) * 0.5, (screen.y - ch) * 0.5);
            // Swallow clicks inside the card body so only buttons or outside clicks act.
            self.hits.push(HitBox {
                rect: [cx, cy, cw, ch],
                action: UiAction::None,
            });

            out.push(rrect(
                [cx + 8.0, cy + 12.0, cw, ch],
                28.0,
                0.0,
                [0.0; 4],
                [0.02, 0.03, 0.06, 0.28],
            ));
            out.push(rrect(
                [cx, cy, cw, ch],
                28.0,
                1.5,
                if dark {
                    [1.0, 1.0, 1.0, 0.12]
                } else {
                    [0.08, 0.09, 0.12, 0.12]
                },
                card_bg,
            ));
            out.push(rrect([cx, cy, cw, 82.0], 28.0, 0.0, [0.0; 4], lime));
            out.push(rrect([cx, cy + 54.0, cw, 28.0], 0.0, 0.0, [0.0; 4], lime));
            push_text(
                &mut out,
                font,
                "Control Center",
                cx + 28.0,
                cy + 34.0,
                24.0,
                ink,
            );
            push_text(
                &mut out,
                font,
                &format!("{}  ·  Layer: {}", cfg.theme.label(), focused_layer),
                cx + 28.0,
                cy + 61.0,
                12.5,
                ink,
            );
            let close_r = [cx + cw - 56.0, cy + 21.0, 40.0, 40.0];
            out.push(rrect(close_r, 20.0, 0.0, [0.0; 4], ink));
            out.push(icon(
                [close_r[0] + 12.0, close_r[1] + 12.0, 16.0, 16.0],
                ICON_CLOSE,
                white,
            ));
            self.hits.push(HitBox {
                rect: close_r,
                action: UiAction::CloseSettings,
            });

            // Two balanced columns
            let col_w = 336.0;
            let lx = cx + 28.0;
            let rx = cx + cw - 28.0 - col_w;
            let mut ly = cy + 106.0;
            let mut ry = cy + 106.0;
            let row_step = 48.0;

            for (label, val, action) in [
                ("Theme", cfg.theme.label(), UiAction::ToggleTheme),
                (
                    "Present Mode",
                    cfg.display.present_mode.label(),
                    UiAction::CyclePresentMode,
                ),
                ("Reflex", cfg.display.reflex.label(), UiAction::CycleReflex),
                ("Window Layer", focused_layer, UiAction::CycleFocusedLayer),
            ] {
                push_text(&mut out, font, label, lx, ly + 17.0, 13.5, muted_txt);
                let pill = [lx + col_w - 156.0, ly + 2.0, 156.0, 32.0];
                out.push(rrect(pill, 16.0, 1.0, [0.08, 0.09, 0.12, 0.14], pill_bg));
                push_text_centered(
                    &mut out,
                    font,
                    val,
                    pill[0] + pill[2] * 0.5,
                    pill[1] + pill[3] * 0.5,
                    12.5,
                    card_txt,
                );
                self.hits.push(HitBox { rect: pill, action });
                ly += row_step;
            }
            for (label, on, action) in [
                ("VRR", cfg.display.vrr_enabled, UiAction::ToggleVrr),
                (
                    "Incremental",
                    cfg.display.incremental_present,
                    UiAction::ToggleIncremental,
                ),
                (
                    "Damage Debug",
                    cfg.display.show_damage_overlay,
                    UiAction::ToggleDamageOverlay,
                ),
            ] {
                push_switch_row(
                    &mut out,
                    &mut self.hits,
                    font,
                    lx,
                    ly,
                    col_w,
                    label,
                    on,
                    muted_txt,
                    ink,
                    lime,
                    pill_bg,
                    white,
                    action,
                );
                ly += row_step;
            }

            for (label, on, action) in [
                ("3D Tilt", cfg.motion.tilt_enabled, UiAction::ToggleTilt),
                (
                    "Cursor in Capture",
                    cfg.capture.include_cursor,
                    UiAction::ToggleCursorInCapture,
                ),
                (
                    "HUD in Capture",
                    cfg.capture.include_hud,
                    UiAction::ToggleHudInCapture,
                ),
            ] {
                push_switch_row(
                    &mut out,
                    &mut self.hits,
                    font,
                    rx,
                    ry,
                    col_w,
                    label,
                    on,
                    muted_txt,
                    ink,
                    lime,
                    pill_bg,
                    white,
                    action,
                );
                ry += row_step;
            }
            for (label, val, minus, plus) in [
                (
                    "Roundness",
                    format!("{:.0} px", cfg.motion.corner_radius),
                    UiAction::AdjustCornerRadius(-2.0),
                    UiAction::AdjustCornerRadius(2.0),
                ),
                (
                    "Tilt Angle",
                    format!("{:.0}°", cfg.motion.max_yaw.to_degrees()),
                    UiAction::AdjustMaxTilt(-0.015),
                    UiAction::AdjustMaxTilt(0.015),
                ),
                (
                    "Record FPS",
                    format!("{} fps", cfg.capture.fps),
                    UiAction::AdjustCaptureFps(-15),
                    UiAction::AdjustCaptureFps(15),
                ),
            ] {
                push_text(&mut out, font, label, rx, ry + 17.0, 13.5, muted_txt);
                let mr = [rx + col_w - 144.0, ry + 4.0, 30.0, 28.0];
                let pr = [rx + col_w - 30.0, ry + 4.0, 30.0, 28.0];
                out.push(rrect(mr, 14.0, 0.0, [0.0; 4], ink));
                push_text_centered(&mut out, font, "-", mr[0] + 15.0, mr[1] + 14.0, 15.0, white);
                push_text_centered(
                    &mut out,
                    font,
                    &val,
                    rx + col_w - 72.0,
                    ry + 18.0,
                    12.5,
                    card_txt,
                );
                out.push(rrect(pr, 14.0, 0.0, [0.0; 4], ink));
                push_text_centered(&mut out, font, "+", pr[0] + 15.0, pr[1] + 14.0, 15.0, white);
                self.hits.push(HitBox {
                    rect: mr,
                    action: minus,
                });
                self.hits.push(HitBox {
                    rect: pr,
                    action: plus,
                });
                ry += row_step;
            }

            let save_r = [cx + cw - 224.0, cy + ch - 62.0, 196.0, 42.0];
            out.push(rrect(save_r, 21.0, 0.0, [0.0; 4], violet));
            out.push(icon(
                [save_r[0] + 28.0, save_r[1] + 13.0, 16.0, 16.0],
                ICON_SAVE,
                white,
            ));
            push_text(
                &mut out,
                font,
                "Save noir.toml",
                save_r[0] + 54.0,
                save_r[1] + 21.0,
                14.0,
                white,
            );
            self.hits.push(HitBox {
                rect: save_r,
                action: UiAction::SaveConfig,
            });
            push_text(
                &mut out,
                font,
                "Esc or click outside to close",
                cx + 28.0,
                cy + ch - 41.0,
                12.0,
                muted_txt,
            );
        }

        if self.capture_open {
            bounds.push(DamageRect::full(vp));
            let active_cut = match self.capture_scope {
                CaptureScope::Screen => Some([0.0, 0.0, screen.x, screen.y]),
                CaptureScope::Region => self.selection_rect(),
            };
            let cut = active_cut.unwrap_or([
                screen.x * 0.5,
                screen.y * 0.5,
                screen.x * 0.5,
                screen.y * 0.5,
            ]);
            out.push(UiInstance {
                rect: [0.0, 0.0, screen.x, screen.y],
                uv: cut,
                color: [0.04, 0.05, 0.08, 0.56],
                border_col: if self.capture_kind == CaptureKind::Video {
                    crimson
                } else {
                    lime
                },
                params: [14.0, 2.5, 0.0, 0.0],
                kind: KIND_CUTOUT,
                _pad: [0; 3],
            });

            if self.capture_scope == CaptureScope::Region
                && let Some([x0, y0, x1, y1]) = active_cut
            {
                let accent = if self.capture_kind == CaptureKind::Video {
                    crimson
                } else {
                    lime
                };
                push_dim_pill(
                    &mut out,
                    &mut bounds,
                    font,
                    vp,
                    x0,
                    y0,
                    x1 - x0,
                    y1 - y0,
                    ink,
                    accent,
                );
            }

            let (dw, dh) = (736.0, 64.0);
            let (dx, dy) = ((screen.x - dw) * 0.5, screen.y - dh - 44.0);
            out.push(rrect(
                [dx + 6.0, dy + 8.0, dw, dh],
                32.0,
                0.0,
                [0.0; 4],
                [0.0, 0.0, 0.0, 0.25],
            ));
            out.push(rrect(
                [dx, dy, dw, dh],
                32.0,
                1.5,
                [1.0, 1.0, 1.0, 0.14],
                ink,
            ));

            let scope_bg = [dx + 12.0, dy + 11.0, 168.0, 42.0];
            out.push(rrect(
                scope_bg,
                21.0,
                0.0,
                [0.0; 4],
                [0.15, 0.17, 0.22, 1.0],
            ));
            for (lbl, scope, ox) in [
                ("Region", CaptureScope::Region, 0.0),
                ("Screen", CaptureScope::Screen, 82.0),
            ] {
                let r = [scope_bg[0] + 3.0 + ox, scope_bg[1] + 3.0, 80.0, 36.0];
                let on = self.capture_scope == scope;
                if on {
                    out.push(rrect(r, 18.0, 0.0, [0.0; 4], lime));
                }
                push_text_centered(
                    &mut out,
                    font,
                    lbl,
                    r[0] + 40.0,
                    r[1] + 18.0,
                    12.5,
                    if on { ink } else { white },
                );
                self.hits.push(HitBox {
                    rect: r,
                    action: UiAction::CaptureSetScope(scope),
                });
            }

            let kind_bg = [dx + 190.0, dy + 11.0, 168.0, 42.0];
            out.push(rrect(kind_bg, 21.0, 0.0, [0.0; 4], [0.15, 0.17, 0.22, 1.0]));
            for (lbl, kind, ox) in [
                ("Shot", CaptureKind::Shot, 0.0),
                ("Record", CaptureKind::Video, 82.0),
            ] {
                let r = [kind_bg[0] + 3.0 + ox, kind_bg[1] + 3.0, 80.0, 36.0];
                let on = self.capture_kind == kind;
                if on {
                    out.push(rrect(
                        r,
                        18.0,
                        0.0,
                        [0.0; 4],
                        if kind == CaptureKind::Video {
                            crimson
                        } else {
                            lime
                        },
                    ));
                }
                push_text_centered(
                    &mut out,
                    font,
                    lbl,
                    r[0] + 40.0,
                    r[1] + 18.0,
                    12.5,
                    if on && kind != CaptureKind::Video {
                        ink
                    } else {
                        white
                    },
                );
                self.hits.push(HitBox {
                    rect: r,
                    action: UiAction::CaptureSetKind(kind),
                });
            }

            let cur_r = [dx + 368.0, dy + 11.0, 98.0, 42.0];
            out.push(rrect(
                cur_r,
                21.0,
                1.2,
                if cfg.capture.include_cursor {
                    lime
                } else {
                    [0.28, 0.30, 0.36, 1.0]
                },
                [0.15, 0.17, 0.22, 1.0],
            ));
            push_text_centered(
                &mut out,
                font,
                if cfg.capture.include_cursor {
                    "Cursor On"
                } else {
                    "No Cursor"
                },
                cur_r[0] + 49.0,
                cur_r[1] + 21.0,
                12.0,
                if cfg.capture.include_cursor {
                    lime
                } else {
                    white
                },
            );
            self.hits.push(HitBox {
                rect: cur_r,
                action: UiAction::ToggleCursorInCapture,
            });

            let hud_r = [dx + 474.0, dy + 11.0, 84.0, 42.0];
            out.push(rrect(
                hud_r,
                21.0,
                1.2,
                if cfg.capture.include_hud {
                    lime
                } else {
                    [0.28, 0.30, 0.36, 1.0]
                },
                [0.15, 0.17, 0.22, 1.0],
            ));
            push_text_centered(
                &mut out,
                font,
                if cfg.capture.include_hud {
                    "HUD On"
                } else {
                    "No HUD"
                },
                hud_r[0] + 42.0,
                hud_r[1] + 21.0,
                12.0,
                if cfg.capture.include_hud { lime } else { white },
            );
            self.hits.push(HitBox {
                rect: hud_r,
                action: UiAction::ToggleHudInCapture,
            });

            let exec_r = [dx + 568.0, dy + 11.0, 110.0, 42.0];
            out.push(rrect(exec_r, 21.0, 0.0, [0.0; 4], violet));
            out.push(icon(
                [exec_r[0] + 14.0, exec_r[1] + 13.0, 16.0, 16.0],
                if self.capture_kind == CaptureKind::Video {
                    ICON_RECORD
                } else {
                    ICON_CAMERA
                },
                white,
            ));
            push_text(
                &mut out,
                font,
                if self.capture_kind == CaptureKind::Video {
                    "Start"
                } else {
                    "Capture"
                },
                exec_r[0] + 38.0,
                exec_r[1] + 21.0,
                13.0,
                white,
            );
            self.hits.push(HitBox {
                rect: exec_r,
                action: UiAction::CaptureExecute,
            });

            let xr = [dx + 686.0, dy + 11.0, 38.0, 42.0];
            out.push(rrect(xr, 19.0, 0.0, [0.0; 4], [0.18, 0.20, 0.26, 1.0]));
            out.push(icon(
                [xr[0] + 12.0, xr[1] + 14.0, 14.0, 14.0],
                ICON_CLOSE,
                white,
            ));
            self.hits.push(HitBox {
                rect: xr,
                action: UiAction::CaptureClose,
            });
        }

        self.last_overlay_bounds = bounds.clone();
        (out, bounds)
    }
}

#[allow(clippy::too_many_arguments)]
fn push_switch_row(
    out: &mut Vec<UiInstance>,
    hits: &mut Vec<HitBox>,
    font: &FontAtlas,
    x: f32,
    y: f32,
    col_w: f32,
    label: &str,
    on: bool,
    label_col: [f32; 4],
    ink: [f32; 4],
    lime: [f32; 4],
    off_bg: [f32; 4],
    knob_off: [f32; 4],
    action: UiAction,
) {
    push_text(out, font, label, x, y + 17.0, 13.5, label_col);
    let sw = [x + col_w - 58.0, y + 4.0, 58.0, 28.0];
    out.push(rrect(
        sw,
        14.0,
        1.0,
        if on { lime } else { [0.08, 0.09, 0.12, 0.18] },
        if on { lime } else { off_bg },
    ));
    let kx = if on { sw[0] + 32.0 } else { sw[0] + 4.0 };
    out.push(rrect(
        [kx, sw[1] + 4.0, 20.0, 20.0],
        10.0,
        0.0,
        [0.0; 4],
        if on { ink } else { knob_off },
    ));
    hits.push(HitBox { rect: sw, action });
}

#[allow(clippy::too_many_arguments)]
fn push_dim_pill(
    out: &mut Vec<UiInstance>,
    bounds: &mut Vec<DamageRect>,
    font: &FontAtlas,
    vp: Extent2D,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    bg: [f32; 4],
    fg: [f32; 4],
) {
    let dim = format!("{:.0} x {:.0}", w.max(0.0), h.max(0.0));
    let bw = font.measure_width(&dim, 12.0) + 22.0;
    let by = if y > 34.0 { y - 30.0 } else { y + 8.0 };
    let bx = x.clamp(4.0, (vp.width as f32 - bw - 4.0).max(4.0));
    out.push(rrect([bx, by, bw, 24.0], 12.0, 0.0, [0.0; 4], bg));
    push_text_centered(out, font, &dim, bx + bw * 0.5, by + 12.0, 12.0, fg);
    bounds.push(DamageRect::from_f32_bounds(
        bx,
        by,
        bx + bw,
        by + 24.0,
        4.0,
        vp,
    ));
}

fn rrect(
    rect: [f32; 4],
    radius: f32,
    bw: f32,
    border_col: [f32; 4],
    color: [f32; 4],
) -> UiInstance {
    UiInstance {
        rect,
        uv: [0.0; 4],
        color,
        border_col,
        params: [radius, bw, 0.0, 0.0],
        kind: KIND_RECT,
        _pad: [0; 3],
    }
}
fn diamond(rect: [f32; 4], color: [f32; 4]) -> UiInstance {
    UiInstance {
        rect,
        uv: [0.0; 4],
        color,
        border_col: [0.0; 4],
        params: [0.0; 4],
        kind: KIND_DIAMOND,
        _pad: [0; 3],
    }
}
fn ring(rect: [f32; 4], radius: f32, bw: f32, border_col: [f32; 4]) -> UiInstance {
    UiInstance {
        rect,
        uv: [0.0; 4],
        color: [0.0; 4],
        border_col,
        params: [radius, bw, 0.0, 0.0],
        kind: KIND_RING,
        _pad: [0; 3],
    }
}
fn icon(rect: [f32; 4], icon_id: f32, color: [f32; 4]) -> UiInstance {
    UiInstance {
        rect,
        uv: [0.0; 4],
        color,
        border_col: [0.0; 4],
        params: [0.0, 0.0, 0.0, icon_id],
        kind: KIND_ICON,
        _pad: [0; 3],
    }
}
fn push_text(
    out: &mut Vec<UiInstance>,
    font: &FontAtlas,
    text: &str,
    x: f32,
    center_y: f32,
    size_px: f32,
    color: [f32; 4],
) {
    let scale = size_px / RASTER_PX;
    let baseline = center_y + (font.ascent * scale) * 0.36;
    let mut cx = x;
    for ch in text.chars() {
        let g = font.glyph(ch);
        if g.width > 0.0 && g.height > 0.0 {
            out.push(UiInstance {
                rect: [
                    cx + g.left * scale,
                    baseline - g.top * scale,
                    g.width * scale,
                    g.height * scale,
                ],
                uv: g.uv,
                color,
                border_col: [0.0; 4],
                params: [0.0; 4],
                kind: KIND_GLYPH,
                _pad: [0; 3],
            });
        }
        cx += g.advance * scale;
    }
}
fn push_text_centered(
    out: &mut Vec<UiInstance>,
    font: &FontAtlas,
    text: &str,
    cx: f32,
    cy: f32,
    size_px: f32,
    color: [f32; 4],
) {
    push_text(
        out,
        font,
        text,
        cx - font.measure_width(text, size_px) * 0.5,
        cy,
        size_px,
        color,
    );
}
