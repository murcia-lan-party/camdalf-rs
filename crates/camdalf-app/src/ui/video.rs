//! Zona de vídeo: imagen, superposiciones y entrada con el ratón.

use super::theme;
use crate::app::{CamdalfApp, FrameInput};
use crate::input::drag_velocity;
use crate::video_view::{fit_rect, magnifier_uv, VideoPaint};
use camdalf_core::{FocusMode, Roi};
use eframe::egui_wgpu;
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Ui};
use std::time::Instant;

/// Zona muerta del joystick del ratón, en puntos.
const DRAG_DEAD: f32 = 10.0;

pub fn video_area(app: &mut CamdalfApp, ui: &mut Ui, area: Rect, fi: &mut FrameInput, _now: Instant) {
    ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
        let avail = area;
        let resp = ui.allocate_rect(avail, Sense::click_and_drag());
        let painter = ui.painter_at(avail);
        painter.rect_filled(avail, 0.0, Color32::BLACK);
        let frame = app.latest.clone();
        let vr = frame.as_ref().map(|f| fit_rect(avail, f.width, f.height)).unwrap_or(avail);

        if let Some(f) = &frame {
            if app.gpu_ok {
                painter.add(egui_wgpu::Callback::new_paint_callback(
                    vr,
                    VideoPaint { frame: Some(f.clone()), peaking: app.peaking_mask.clone(), slot: 0, uv_rect: [0.0, 0.0, 1.0, 1.0] },
                ));
            }
        } else {
            no_video(app, &painter, avail);
        }

        // --- ratón
        let ctx = ui.ctx().clone();
        let (origin, latest, primary_down) =
            ctx.input(|i| (i.pointer.press_origin(), i.pointer.latest_pos(), i.pointer.primary_down()));
        app.joystick = None;
        if resp.is_pointer_button_down_on() && primary_down {
            if let (Some(o), Some(p)) = (origin, latest) {
                let radius = (app.prefs.joystick_radius * vr.width().min(vr.height())).max(60.0);
                fi.drag = drag_velocity(p - o, radius, DRAG_DEAD);
                if (p - o).length() > DRAG_DEAD {
                    app.joystick = Some((o, p));
                }
            }
        }
        if resp.double_clicked() {
            app.toggle_clean(&ctx, false);
        } else if resp.clicked() || resp.secondary_clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let mode = app.focus_status.as_ref().map(|s| s.mode);
                if vr.contains(p) && (resp.secondary_clicked() || mode == Some(FocusMode::SoftwareRoi)) {
                    set_roi_at(app, vr, p);
                }
            }
        }
        if resp.hovered() {
            fi.wheel_dy = ctx.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        egui::Event::MouseWheel { delta, .. } => Some(delta.y),
                        _ => None,
                    })
                    .sum()
            });
        }

        // --- superposiciones (cada una se puede quitar para una señal limpia)
        if frame.is_some() {
            overlays(app, &painter, vr);
            if app.prefs.magnifier > 0 {
                magnifier(app, &painter, vr);
            }
        }
        if app.prefs.overlay_tally {
            let t = app.obs_snap.tally;
            let col = if t.program {
                Some(theme::PROGRAM)
            } else if t.preview() {
                Some(theme::PREVIEW)
            } else {
                None
            };
            if let Some(c) = col {
                painter.rect_stroke(vr, CornerRadius::ZERO, Stroke::new(6.0, c), StrokeKind::Inside);
            }
        }
        if let Some((o, p)) = app.joystick {
            if !app.clean {
                painter.circle_stroke(o, DRAG_DEAD, Stroke::new(1.5, Color32::from_white_alpha(160)));
                painter.line_segment([o, p], Stroke::new(2.0, Color32::from_white_alpha(140)));
                painter.circle_filled(p, 4.0, Color32::from_white_alpha(200));
            }
        }
    });
}

fn set_roi_at(app: &mut CamdalfApp, vr: Rect, p: Pos2) {
    let u = (p.x - vr.min.x) / vr.width();
    let v = (p.y - vr.min.y) / vr.height();
    let roi = Roi::around(u, v, app.session.profile.focus.roi_size);
    match app.session.focus() {
        Some(e) => {
            e.set_roi(Some(roi));
            app.msg(format!("Zona de enfoque en ({:.0} %, {:.0} %)", u * 100.0, v * 100.0));
        }
        None => app.err("El enfoque no está disponible todavía"),
    }
}

fn to_screen(vr: Rect, r: Roi) -> Rect {
    Rect::from_min_size(
        egui::pos2(vr.min.x + r.x * vr.width(), vr.min.y + r.y * vr.height()),
        egui::vec2(r.w * vr.width(), r.h * vr.height()),
    )
}

fn overlays(app: &CamdalfApp, p: &egui::Painter, vr: Rect) {
    let c = vr.center();
    let line = Stroke::new(1.0, Color32::from_white_alpha(110));
    if app.prefs.overlay_thirds {
        for k in [1.0 / 3.0, 2.0 / 3.0] {
            let x = vr.min.x + vr.width() * k;
            let y = vr.min.y + vr.height() * k;
            p.line_segment([egui::pos2(x, vr.min.y), egui::pos2(x, vr.max.y)], line);
            p.line_segment([egui::pos2(vr.min.x, y), egui::pos2(vr.max.x, y)], line);
        }
    }
    if app.prefs.overlay_cross {
        p.line_segment([egui::pos2(vr.min.x, c.y), egui::pos2(vr.max.x, c.y)], line);
        p.line_segment([egui::pos2(c.x, vr.min.y), egui::pos2(c.x, vr.max.y)], line);
    }
    if app.prefs.overlay_dot {
        p.circle_filled(c, 5.0, Color32::from_black_alpha(160));
        p.circle_filled(c, 3.5, theme::OVERLAY);
    }
    if app.prefs.overlay_roi {
        if let Some(st) = &app.focus_status {
            let show = st.mode == FocusMode::SoftwareRoi || st.state.is_busy() || app.prefs.magnifier > 0;
            if show {
                let r = to_screen(vr, st.roi);
                let col = if st.state.is_busy() { theme::WARN } else { theme::OVERLAY };
                p.rect_stroke(r, CornerRadius::same(2), Stroke::new(1.5, col), StrokeKind::Middle);
            }
        }
    }
    if app.prefs.overlay_stats {
        let mut lines = Vec::new();
        match &app.vstats {
            Some(v) if v.width > 0 => {
            lines.push(format!(
                "{}x{} {} {} · {:.0} fps (mostrados {:.0})",
                v.width,
                v.height,
                v.codec.map(|c| c.name()).unwrap_or("?"),
                v.decoder.map(|d| d.label()).unwrap_or("?"),
                v.fps,
                app.presented_fps
            ));
            lines.push(v.latency_line());
            }
            _ => lines.push("sin vídeo".to_string()),
        }
        let st = &app.ptz_state;
        if st.rtt.samples > 0 {
            lines.push(format!("PTZ RTT {:.0} ms (media {:.0}) · parada {:.0} ms", st.rtt.last_ms, st.rtt.avg_ms, st.rtt.last_stop_ms));
        }
        if let Some(f) = &app.focus_status {
            lines.push(format!("Nitidez {:.0} (máx {:.0}) · {}", f.sharpness, f.sharpness_peak, f.state.label()));
        }
        let text = lines.join("\n");
        let font = FontId::monospace(12.5);
        let galley = p.layout_no_wrap(text, font, Color32::WHITE);
        let pos = vr.min + egui::vec2(10.0, 10.0);
        let bg = Rect::from_min_size(pos, galley.size()).expand(6.0);
        p.rect_filled(bg, CornerRadius::same(4), Color32::from_black_alpha(150));
        p.galley(pos, galley, Color32::WHITE);
    }
}

fn magnifier(app: &CamdalfApp, p: &egui::Painter, vr: Rect) {
    let Some(f) = &app.latest else { return };
    let zoom = app.prefs.magnifier as f32;
    let w = (vr.width() * 0.34).clamp(180.0, 520.0);
    let h = w * f.height as f32 / f.width.max(1) as f32;
    let rect = Rect::from_min_size(vr.max - egui::vec2(w + 12.0, h + 12.0), egui::vec2(w, h));
    let roi = app.focus_status.as_ref().map(|s| s.roi).unwrap_or(Roi::CENTER);
    let center = (roi.x + roi.w / 2.0, roi.y + roi.h / 2.0);
    let uv = magnifier_uv(center, zoom, rect.size(), vr.size());
    p.rect_filled(rect.expand(2.0), CornerRadius::same(3), Color32::BLACK);
    p.add(egui_wgpu::Callback::new_paint_callback(
        rect,
        VideoPaint { frame: Some(f.clone()), peaking: app.peaking_mask.clone(), slot: 1, uv_rect: uv },
    ));
    p.rect_stroke(rect.expand(2.0), CornerRadius::same(3), Stroke::new(1.5, theme::OVERLAY), StrokeKind::Outside);
    p.text(rect.min + egui::vec2(8.0, 6.0), Align2::LEFT_TOP, format!("×{}", app.prefs.magnifier), FontId::proportional(14.0), theme::OVERLAY);
}

fn no_video(app: &CamdalfApp, p: &egui::Painter, avail: Rect) {
    let mut lines = Vec::new();
    if !app.gpu_ok {
        lines.push("No hay GPU (wgpu) para dibujar el vídeo".to_string());
    }
    match &app.vstats {
        Some(v) => {
            lines.push(v.state_text.clone());
            lines.extend(v.warnings().into_iter().take(2));
        }
        None => {
            if app.ptz_state.status.is_connected() {
                lines.push("La cámara no anuncia ningún flujo RTSP: pon la ruta en Conexión".into());
            } else {
                lines.push(format!("Cámara: {}", app.ptz_state.status.label()));
            }
        }
    }
    let text = lines.join("\n");
    let galley = p.layout(text, FontId::proportional(16.0), theme::TEXT_WEAK, (avail.width() - 80.0).max(200.0));
    let pos = avail.center() - galley.size() / 2.0;
    p.galley(pos, galley, theme::TEXT_WEAK);
}
