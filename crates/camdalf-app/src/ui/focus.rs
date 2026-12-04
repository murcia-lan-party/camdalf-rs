//! Pestaña Enfoque: modos, foco manual, AF, zona, medidor, ayudas y calibración.

use super::{hold_button, section, theme, weak};
use crate::app::{CamdalfApp, FrameInput};
use camdalf_core::{FocusMode, FocusSettings};
use camdalf_focus::{mode_availability, Dir, FocusState, NudgeSize};
use egui::{Color32, CornerRadius, RichText, Sense, Stroke, Ui};
use std::time::Instant;

pub fn mode_label(m: FocusMode) -> (&'static str, &'static str) {
    match m {
        FocusMode::CameraAuto => ("AF continuo de la cámara", "La cámara enfoca sola todo el tiempo, si tiene autoenfoque."),
        FocusMode::Manual => ("Manual", "Tú mueves el foco (cerca/lejos o pasos) y se queda fijo."),
        FocusMode::OnePush => ("Un toque", "«Enfocar ahora» hace una pasada de AF en el centro y bloquea."),
        FocusMode::SoftwareRoi => ("AF por zona (clic)", "Clic en el vídeo sobre el sujeto: enfoca esa zona y bloquea."),
        FocusMode::AfterMove => ("Reenfocar tras mover", "Al terminar un movimiento, zoom o preset, espera y enfoca una vez."),
    }
}

fn update_settings(app: &mut CamdalfApp, f: impl FnOnce(&mut FocusSettings)) {
    let mut s = app.session.profile.focus.clone();
    f(&mut s);
    if s != app.session.profile.focus {
        app.session.set_focus_settings(s);
        app.mark_cfg_dirty();
    }
}

pub fn tab(app: &mut CamdalfApp, ui: &mut Ui, fi: &mut FrameInput) {
    let Some(st) = app.focus_status.clone() else {
        section(ui, "Enfoque");
        let why = app.session.focus_error.clone().unwrap_or_else(|| {
            format!("Esperando conexión con la cámara ({}).", app.ptz_state.status.label())
        });
        ui.label(weak(why));
        return;
    };
    let caps = st.caps;

    // --- estado
    section(ui, "Estado");
    let col = match st.state {
        FocusState::Locked => theme::OK,
        FocusState::Failed | FocusState::Unavailable => theme::ERR,
        s if s.is_busy() => theme::WARN,
        FocusState::WaitingSettle => theme::WARN,
        _ => theme::TEXT,
    };
    ui.horizontal(|ui| {
        ui.label(RichText::new(st.state.label()).strong().color(col));
        if let Some(s) = st.strategy {
            ui.label(weak(s.label()));
        }
        if let Some(d) = st.last_run {
            ui.label(weak(format!("última pasada {:.1} s", d.as_secs_f32())));
        }
    });
    if st.state.is_busy() {
        ui.add(egui::ProgressBar::new(st.progress.clamp(0.0, 1.0)).desired_height(8.0));
    }
    if !st.message.is_empty() {
        ui.label(RichText::new(&st.message).size(12.5));
    }

    // --- modos
    section(ui, "Modo");
    for m in FocusMode::ALL {
        let avail = mode_availability(caps, m);
        let (label, expl) = mode_label(m);
        let r = ui.add_enabled(avail.is_ok(), egui::RadioButton::new(st.mode == m, RichText::new(label).strong()));
        if r.clicked() && st.mode != m {
            if let Some(e) = app.session.focus() {
                e.set_mode(m);
            }
            app.session.profile.focus.mode = m;
            app.mark_cfg_dirty();
            app.msg(format!("Modo de enfoque: {label}"));
        }
        ui.indent(("modo", m as u8), |ui| match avail {
            Ok(()) => {
                ui.label(weak(expl));
            }
            Err(why) => {
                ui.label(RichText::new(format!("No disponible: {why}")).size(12.0).color(theme::WARN));
            }
        });
    }

    // --- manual
    section(ui, "Foco manual");
    let w = ui.available_width();
    ui.horizontal(|ui| {
        let sz = egui::vec2((w - 8.0) / 2.0, 48.0);
        if hold_button(ui, "Cerca  (R)", sz) {
            fi.focus = Some(Dir::Near);
        }
        if hold_button(ui, "Lejos  (F)", sz) {
            fi.focus = Some(Dir::Far);
        }
    });
    egui::Grid::new("pasos").num_columns(4).spacing([6.0, 4.0]).show(ui, |ui| {
        let bw = (w - 90.0 - 18.0) / 3.0;
        for (dir, name) in [(Dir::Near, "Paso cerca"), (Dir::Far, "Paso lejos")] {
            super::key(ui, name);
            for (size, t) in [(NudgeSize::Fine, "fino"), (NudgeSize::Medium, "medio"), (NudgeSize::Coarse, "grueso")] {
                if ui.add_sized([bw, 28.0], egui::Button::new(t)).clicked() {
                    if let Some(e) = app.session.focus() {
                        e.nudge(dir, size);
                    }
                }
            }
            ui.end_row();
        }
    });
    let mut speed = app.session.profile.focus.speed;
    ui.horizontal(|ui| {
        ui.label("Velocidad");
        if ui.add(egui::Slider::new(&mut speed, 0.05..=1.0).fixed_decimals(2)).changed() {
            update_settings(app, |s| s.speed = speed);
        }
    });
    if caps.absolute {
        let id = ui.scope_id().with("foco_abs");
        let mut pos: f32 = ui.data(|d| d.get_temp(id)).or(app.ptz_state.focus_position).unwrap_or(0.5);
        ui.horizontal(|ui| {
            ui.label("Posición");
            let r = ui.add(egui::Slider::new(&mut pos, 0.0..=1.0).fixed_decimals(3));
            if r.changed() {
                ui.data_mut(|d| d.insert_temp(id, pos));
            }
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                if let Some(e) = app.session.focus() {
                    e.set_absolute(pos);
                }
                ui.data_mut(|d| d.remove::<f32>(id));
            }
        });
    } else if let Some(p) = app.ptz_state.focus_position {
        ui.label(weak(format!("Posición informada: {:.3}", p)));
    }

    // --- AF
    section(ui, "Autoenfoque");
    ui.horizontal(|ui| {
        let bw = (w - 8.0) / 2.0;
        let go = egui::Button::new(RichText::new("Enfocar ahora  (T)").strong()).fill(theme::ACCENT);
        if ui.add_sized([bw, 38.0], go).clicked() {
            app.focus_now();
        }
        if ui.add_sized([bw, 38.0], egui::Button::new("Cancelar")).clicked() {
            if let Some(e) = app.session.focus() {
                e.abort();
            }
        }
    });
    let movable_af = caps.continuous || caps.absolute;
    if ui
        .add_enabled(movable_af && !st.state.is_busy(), egui::Button::new("Barrido completo"))
        .on_hover_text("Recorre todo el foco de un extremo a otro y se queda con el punto más nítido (lento pero seguro)")
        .clicked()
    {
        if let Some(e) = app.session.focus() {
            e.full_sweep();
            app.msg("Barrido completo del foco…");
        }
    }
    ui.label(weak("En AF por zona: clic izquierdo en el vídeo. En cualquier modo, clic derecho cambia la zona que se mide."));
    let mut roi = app.session.profile.focus.roi_size;
    ui.horizontal(|ui| {
        ui.label("Tamaño de zona");
        if ui.add(egui::Slider::new(&mut roi, 0.08..=0.6).fixed_decimals(2)).changed() {
            update_settings(app, |s| s.roi_size = roi);
        }
    });
    if ui.button("Zona al centro").clicked() {
        if let Some(e) = app.session.focus() {
            e.set_roi(None);
        }
    }

    // --- nitidez
    section(ui, "Nitidez");
    meter(ui, st.sharpness, st.sharpness_peak);
    history(ui, app);
    ui.horizontal(|ui| {
        ui.label(weak(format!("valor {:.0} · máx {:.0} · luz {:.0}", st.sharpness, st.sharpness_peak, st.luma)));
        if ui.small_button("Reiniciar máximo").clicked() {
            if let Some(e) = app.session.focus() {
                e.reset_peak();
            }
        }
    });

    // --- ayudas
    section(ui, "Ayudas visuales");
    if ui.checkbox(&mut app.prefs.peaking, "Focus peaking (P): bordes nítidos en rojo").changed() {
        app.mark_prefs_dirty();
    }
    ui.add_enabled_ui(app.prefs.peaking, |ui| {
        ui.horizontal(|ui| {
            ui.label("Sensibilidad");
            if ui.add(egui::Slider::new(&mut app.prefs.peaking_sensitivity, 0.0..=1.0).fixed_decimals(2)).changed() {
                app.mark_prefs_dirty();
            }
        });
    });
    ui.horizontal(|ui| {
        ui.label("Lupa (M)");
        for (v, t) in [(0u8, "No"), (2, "×2"), (4, "×4")] {
            if ui.selectable_value(&mut app.prefs.magnifier, v, t).changed() {
                app.mark_prefs_dirty();
            }
        }
    });

    // --- calibración y tiempos
    section(ui, "Calibración");
    let s = app.session.profile.focus.clone();
    let cal = if s.latency_ms > 0 { format!("retardo {} ms · holgura {} ms", s.latency_ms, s.backlash_ms) } else { "sin calibrar (se usan valores típicos)".into() };
    ui.label(cal);
    if s.latency_ms == 0 {
        egui::Frame::new().fill(egui::Color32::from_rgb(0x3a, 0x2e, 0x14)).corner_radius(6).inner_margin(8).show(ui, |ui| {
            ui.label(
                RichText::new("Calibra el enfoque una vez para esta cámara: el autoenfoque será el doble de rápido.")
                    .color(theme::WARN)
                    .strong(),
            );
        });
    }
    ui.label(weak(format!("En uso por el motor: retardo {} ms · holgura {} ms", st.latency_ms, st.backlash_ms)));
    let movable = caps.continuous || caps.absolute;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(movable && !st.state.is_busy(), egui::Button::new("Calibrar retardo y holgura"))
            .on_hover_text("Enfoca, mide cuánto tarda el foco en verse y cuánto se pierde al invertir, y lo guarda en esta cámara")
            .clicked()
        {
            if let Some(e) = app.session.focus() {
                e.calibrate();
                app.msg("Calibrando el foco: no muevas la cámara (puede tardar un minuto)");
            }
        }
        if s.latency_ms > 0 && ui.button("Olvidar").clicked() {
            update_settings(app, |s| {
                s.latency_ms = 0;
                s.backlash_ms = 0;
            });
        }
    });
    if let Some(c) = app.last_calibration {
        ui.label(RichText::new(format!("Última calibración: {} ms / {} ms (guardada)", c.latency_ms, c.backlash_ms)).color(theme::OK).size(12.5));
    }
    let mut settle = s.settle_ms as f32 / 1000.0;
    let mut zsettle = s.zoom_settle_ms as f32 / 1000.0;
    egui::Grid::new("tiempos").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
        super::key(ui, "Espera tras mover");
        if ui.add(egui::Slider::new(&mut settle, 0.3..=10.0).suffix(" s").fixed_decimals(1)).changed() {
            update_settings(app, |s| s.settle_ms = (settle * 1000.0) as u32);
        }
        ui.end_row();
        super::key(ui, "Espera tras zoom");
        if ui.add(egui::Slider::new(&mut zsettle, 1.0..=15.0).suffix(" s").fixed_decimals(1)).changed() {
            update_settings(app, |s| s.zoom_settle_ms = (zsettle * 1000.0) as u32);
        }
        ui.end_row();
    });
    let mut inv = s.invert;
    if ui.checkbox(&mut inv, "Invertir cerca/lejos").on_hover_text("Si «Cerca» aleja el foco en esta cámara. Reconecta el control PTZ.").changed() {
        update_settings(app, |s| s.invert = inv);
    }
    let yes = |b: bool| if b { "sí" } else { "no" };
    let via = app.ptz_state.focus.drive_via.map(super::status::short_backend).unwrap_or("—");
    ui.label(weak(format!(
        "Cámara: foco continuo {} · absoluto {} · AF propio {} · un toque nativo {} · vía {via}",
        yes(caps.continuous),
        yes(caps.absolute),
        yes(caps.camera_af),
        yes(caps.native_one_push)
    )));
}

fn meter(ui: &mut Ui, v: f32, peak: f32) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 20.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(0x0e, 0x10, 0x13));
    let frac = (v / 100.0).clamp(0.0, 1.0);
    let fill = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * frac, rect.height()));
    let col = if peak > 0.0 && v >= peak * 0.97 { theme::OK } else { theme::ACCENT };
    p.rect_filled(fill, CornerRadius::same(4), col);
    let px = rect.min.x + rect.width() * (peak / 100.0).clamp(0.0, 1.0);
    p.line_segment([egui::pos2(px, rect.min.y - 2.0), egui::pos2(px, rect.max.y + 2.0)], Stroke::new(2.0, theme::OVERLAY));
}

fn history(ui: &mut Ui, app: &CamdalfApp) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 54.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(0x0e, 0x10, 0x13));
    let now = Instant::now();
    let span = 20.0;
    let pts: Vec<egui::Pos2> = app
        .sharp_hist
        .iter()
        .map(|(t, v)| {
            let age = now.duration_since(*t).as_secs_f32();
            egui::pos2(rect.max.x - rect.width() * (age / span), rect.max.y - 3.0 - (rect.height() - 6.0) * (v / 100.0).clamp(0.0, 1.0))
        })
        .filter(|p| p.x >= rect.min.x)
        .collect();
    if pts.len() > 1 {
        p.add(egui::Shape::line(pts, Stroke::new(1.5, theme::OK)));
    }
    p.text(rect.min + egui::vec2(6.0, 4.0), egui::Align2::LEFT_TOP, "últimos 20 s", egui::FontId::proportional(11.0), theme::TEXT_WEAK);
}
