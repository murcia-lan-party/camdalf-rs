//! Pestaña Control: cruceta, zoom, velocidad, presets, foto y superposiciones.

use super::{hold_button, pad_cell, section, theme, weak};
use crate::app::{CamdalfApp, FrameInput};
use camdalf_focus::Dir;
use camdalf_ptz::Command;
use egui::{RichText, Ui};

pub(crate) const PAD: [[(i8, i8); 3]; 3] = [[(-1, 1), (0, 1), (1, 1)], [(-1, 0), (0, 0), (1, 0)], [(-1, -1), (0, -1), (1, -1)]];

pub fn tab(app: &mut CamdalfApp, ui: &mut Ui, fi: &mut FrameInput) {
    section(ui, "Movimiento");
    ui.horizontal(|ui| {
        // Cruceta 3x3 con casillas grandes.
        let cell = 66.0;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            for row in PAD {
                ui.horizontal(|ui| {
                    for d in row {
                        let r = pad_cell(ui, cell, d);
                        if d == (0, 0) {
                            if r.clicked() || r.is_pointer_button_down_on() {
                                fi.stop = true;
                            }
                            r.on_hover_text("Parar todo (Espacio)");
                        } else if r.is_pointer_button_down_on() {
                            fi.pad = (d.0 as f32, d.1 as f32);
                        }
                    }
                });
            }
        });
        ui.add_space(6.0);
        ui.vertical(|ui| {
            let w = ui.available_width();
            let sz = egui::vec2(w, 46.0);
            if hold_button(ui, "Zoom +", sz) {
                fi.zoom = 1.0;
            }
            if hold_button(ui, "Zoom -", sz) {
                fi.zoom = -1.0;
            }
            ui.horizontal(|ui| {
                let half = egui::vec2((w - 6.0) / 2.0, 40.0);
                if hold_button(ui, "Cerca", half) {
                    fi.focus = Some(Dir::Near);
                }
                if hold_button(ui, "Lejos", half) {
                    fi.focus = Some(Dir::Far);
                }
            });
            if ui.add_sized([w, 30.0], egui::Button::new("Enfocar ahora")).clicked() {
                app.focus_now();
            }
        });
    });
    ui.add_space(4.0);
    let stop = egui::Button::new(RichText::new("PARAR  (Espacio)").strong().color(egui::Color32::WHITE)).fill(theme::STOP);
    if ui.add_sized([ui.available_width(), 38.0], stop).clicked() {
        fi.stop = true;
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Velocidad");
        let mut s = crate::app::speed_of(&app.cfg);
        if ui.add(egui::Slider::new(&mut s, 0.05..=1.0).fixed_decimals(2)).changed() {
            app.cfg.speed = Some(s);
            app.mark_cfg_dirty();
        }
    });
    ui.label(weak("Mayús = fino (30 %). Arrastra sobre el vídeo como un joystick; la rueda hace zoom."));

    presets(app, ui);

    section(ui, "Posición");
    ui.horizontal(|ui| {
        let w = (ui.available_width() - 16.0) / 3.0;
        if ui.add_sized([w, 32.0], egui::Button::new("Home")).on_hover_text("Posición inicial (H)").clicked() {
            app.ptz_command(Command::Home, "Posición inicial");
        }
        if ui.add_sized([w, 32.0], egui::Button::new("Centrar")).on_hover_text("Vista general: pan 0, tilt 0, zoom 0").clicked() {
            app.ptz_command(Command::Center, "Centrando (vista general)");
        }
        let snap = egui::Button::new(if app.snapshot_pending { "Guardando…" } else { "Foto" });
        if ui
            .add_enabled_ui(!app.snapshot_pending, |ui| ui.add_sized([w, 32.0], snap))
            .inner
            .on_hover_text("Foto de la cámara (o del fotograma actual) en la carpeta de imágenes")
            .clicked()
        {
            app.take_snapshot();
        }
    });

    section(ui, "Vídeo");
    ui.horizontal(|ui| {
        ui.label("Flujo");
        let mut main = app.session.profile.use_main_stream;
        let a = ui.selectable_value(&mut main, false, "Secundario");
        let b = ui.selectable_value(&mut main, true, "Principal");
        if a.changed() || b.changed() {
            app.session.profile.use_main_stream = main;
            app.session.restart_video();
            app.mark_cfg_dirty();
        }
        ui.separator();
        let mut udp = app.session.profile.rtsp_udp;
        let a = ui.selectable_value(&mut udp, false, "TCP");
        let b = ui.selectable_value(&mut udp, true, "UDP");
        if a.changed() || b.changed() {
            app.session.profile.rtsp_udp = udp;
            app.session.restart_video();
            app.mark_cfg_dirty();
        }
    });
    if app.session.stream_fallback {
        ui.label(RichText::new("La cámara sólo anuncia el otro flujo; se usa ese.").size(12.0).color(theme::WARN));
    }
    if let Some(v) = &app.vstats {
        for w in v.warnings().iter().take(3) {
            ui.label(RichText::new(w).size(12.0).color(theme::WARN));
        }
    }

    section(ui, "Superposiciones");
    let p = &mut app.prefs;
    let mut changed = false;
    egui::Grid::new("superpos").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        changed |= ui.checkbox(&mut p.overlay_dot, "Punto central").changed();
        changed |= ui.checkbox(&mut p.overlay_cross, "Cruz").changed();
        ui.end_row();
        changed |= ui.checkbox(&mut p.overlay_thirds, "Tercios").changed();
        changed |= ui.checkbox(&mut p.overlay_stats, "Estadísticas").changed();
        ui.end_row();
        changed |= ui.checkbox(&mut p.overlay_tally, "Marco de tally").changed();
        changed |= ui.checkbox(&mut p.overlay_roi, "Zona de enfoque").changed();
        ui.end_row();
    });
    if changed {
        app.mark_prefs_dirty();
    }
    ui.label(weak("F11 o doble clic en el vídeo: vista limpia sin paneles (útil para capturar la ventana en OBS)."));
}

fn presets(app: &mut CamdalfApp, ui: &mut Ui) {
    section(ui, "Presets");
    let presets = app.ptz_state.presets.clone();
    let can = app.ptz_state.ptz_caps.presets || !presets.is_empty();
    egui::Frame::new().fill(egui::Color32::from_rgb(0x12, 0x14, 0x18)).corner_radius(6).inner_margin(4).show(ui, |ui| {
        egui::ScrollArea::vertical().id_salt("presets").max_height(168.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if presets.is_empty() {
                ui.label(weak(if app.ptz_state.status.is_connected() { "(sin presets)" } else { "(sin conexión)" }));
            }
            for (i, p) in presets.iter().enumerate() {
                let sel = app.selected_preset == Some(i);
                let key = if i < 9 { format!("{}", i + 1) } else { " ".into() };
                let name = if p.name.is_empty() { format!("Preset {}", p.token) } else { p.name.clone() };
                let text = format!("{key}   {name}   ({})", p.token);
                let r = ui.add(egui::Button::selectable(sel, text).min_size(egui::vec2(ui.available_width(), 24.0)));
                if r.clicked() {
                    app.selected_preset = Some(i);
                    app.preset_name = p.name.clone();
                }
                if r.double_clicked() {
                    app.goto_preset_index(i);
                }
            }
        });
    });
    let sel = app.selected_preset.and_then(|i| presets.get(i).cloned());
    ui.horizontal(|ui| {
        let w = (ui.available_width() - 24.0) / 4.0;
        if ui.add_enabled(sel.is_some(), egui::Button::new("Ir").min_size([w, 30.0].into())).clicked() {
            if let Some(i) = app.selected_preset {
                app.goto_preset_index(i);
            }
        }
        let confirm_id = ui.scope_id().with("confirmar_borrar");
        let confirming: Option<String> = ui.data(|d| d.get_temp(confirm_id));
        let del_label = if confirming.is_some() && confirming == sel.as_ref().map(|p| p.token.clone()) { "¿Seguro?" } else { "Borrar" };
        if ui.add_enabled(sel.is_some(), egui::Button::new(del_label).min_size([w, 30.0].into())).clicked() {
            if let Some(p) = &sel {
                if confirming.as_deref() == Some(p.token.as_str()) {
                    ui.data_mut(|d| d.remove::<String>(confirm_id));
                    app.ptz_command(Command::RemovePreset(p.token.clone()), &format!("Preset {} borrado", p.token));
                    app.selected_preset = None;
                } else {
                    ui.data_mut(|d| d.insert_temp(confirm_id, p.token.clone()));
                }
            }
        }
        if ui.add_enabled(can, egui::Button::new("Refrescar").min_size([w, 30.0].into())).clicked() {
            app.ptz_command(Command::RefreshPresets, "Leyendo presets…");
        }
        if ui.add(egui::Button::new("1–9").min_size([w, 30.0].into())).on_hover_text("Las teclas 1 a 9 van a los nueve primeros presets").clicked() {
            app.help_open = true;
        }
    });
    ui.horizontal(|ui| {
        let te = egui::TextEdit::singleline(&mut app.preset_name).hint_text("Nombre del preset").desired_width(ui.available_width() - 196.0);
        ui.add(te);
        let name = app.preset_name.trim().to_string();
        if ui.add_enabled(can, egui::Button::new("Nuevo")).on_hover_text("Guarda la posición actual como preset nuevo").clicked() {
            let n = if name.is_empty() { format!("Preset {}", presets.len() + 1) } else { name.clone() };
            app.ptz_command(Command::SetPreset { token: None, name: n.clone() }, &format!("Guardando «{n}»…"));
        }
        if ui.add_enabled(sel.is_some(), egui::Button::new("Sobrescribir")).on_hover_text("Guarda la posición actual en el preset seleccionado").clicked() {
            if let Some(p) = &sel {
                let n = if name.is_empty() { p.name.clone() } else { name.clone() };
                app.ptz_command(Command::SetPreset { token: Some(p.token.clone()), name: n }, &format!("Preset {} actualizado", p.token));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::PAD;
    use crate::input::{mix, MotionSources};

    #[test]
    fn pad_buttons_send_what_they_show() {
        for (row, cells) in PAD.iter().enumerate() {
            for (col, d) in cells.iter().enumerate() {
                // Columna 0 = izquierda, fila 0 = arriba.
                assert_eq!(d.0, col as i8 - 1);
                assert_eq!(d.1, 1 - row as i8);
                let src = MotionSources { pad: (d.0 as f32, d.1 as f32), ..Default::default() };
                let v = mix(&src, 0.5, false);
                assert_eq!(v.pan.signum() as i8 * (v.pan != 0.0) as i8, d.0, "pan>0 = derecha");
                assert_eq!(v.tilt.signum() as i8 * (v.tilt != 0.0) as i8, d.1, "tilt>0 = arriba");
            }
        }
    }
}
