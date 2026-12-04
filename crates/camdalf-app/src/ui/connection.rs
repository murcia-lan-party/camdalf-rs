//! Pestaña Conexión: cámaras guardadas y formulario.

use super::{section, theme, weak};
use crate::app::CamdalfApp;
use crate::config_glue::{backend_label, remove_camera, upsert_camera, BACKENDS, CUSTOM_TEMPLATE, RTSP_TEMPLATES};
use egui::{RichText, Ui};

pub fn tab(app: &mut CamdalfApp, ui: &mut Ui) {
    section(ui, "Estado");
    let st = app.ptz_state.clone();
    let col = if st.status.is_connected() { theme::OK } else { theme::WARN };
    super::dot_label(ui, col, format!("{} · {}", app.session.profile.name, st.status.label()));
    if let Some(b) = st.active_backend {
        ui.label(format!("Canal PTZ: {}", b.label()));
        if !st.backend_reason.is_empty() {
            ui.label(weak(&st.backend_reason));
        }
    }
    if let Some(u) = &app.session.stream_url {
        let src = match app.session.stream_source {
            Some(crate::session::StreamSource::Manual) => "ruta manual",
            Some(crate::session::StreamSource::Onvif) => "ONVIF",
            None => "",
        };
        ui.label(weak(format!("Vídeo ({src}): {u}")));
    }

    section(ui, "Cámaras guardadas");
    let names: Vec<(String, String)> = app.cfg.cameras.iter().map(|c| (c.name.clone(), c.host.clone())).collect();
    egui::Frame::new().fill(egui::Color32::from_rgb(0x12, 0x14, 0x18)).corner_radius(6).inner_margin(4).show(ui, |ui| {
        egui::ScrollArea::vertical().id_salt("guardadas").max_height(132.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (i, (n, h)) in names.iter().enumerate() {
                let active = *n == app.session.profile.name && *h == app.session.profile.host;
                let text = format!("{n}   ·   {h}{}", if active { "   (activa)" } else { "" });
                let r = ui.add(egui::Button::selectable(app.selected_saved == Some(i), text).min_size(egui::vec2(ui.available_width(), 24.0)));
                if r.clicked() {
                    app.selected_saved = Some(i);
                    if let Some(c) = app.cfg.cameras.get(i) {
                        app.form = crate::config_glue::ProfileForm::from_profile(c);
                        app.form_template = crate::config_glue::template_for(&app.form.rtsp_main, &app.form.rtsp_sub);
                    }
                }
                if r.double_clicked() {
                    if let Some(c) = app.cfg.cameras.get(i).cloned() {
                        app.connect_profile(c);
                    }
                }
            }
        });
    });
    ui.horizontal(|ui| {
        let sel = app.selected_saved.and_then(|i| app.cfg.cameras.get(i).cloned());
        if ui.add_enabled(sel.is_some(), egui::Button::new("Conectar")).clicked() {
            if let Some(c) = sel.clone() {
                app.connect_profile(c);
            }
        }
        if ui.add_enabled(sel.is_some(), egui::Button::new("Eliminar")).clicked() {
            if let Some(c) = sel {
                if remove_camera(&mut app.cfg, &c.name) {
                    app.selected_saved = None;
                    app.mark_cfg_dirty();
                    app.msg(format!("Cámara «{}» eliminada de la lista", c.name));
                }
            }
        }
    });

    section(ui, "Datos de la cámara");
    let lw = super::label_col_width(ui, FORM_LABELS);
    let fw = (ui.available_width() - lw - 8.0).max(120.0);
    let f = &mut app.form;
    let mut detect = false;
    egui::Grid::new("form").num_columns(2).spacing([8.0, 6.0]).min_col_width(lw).show(ui, |ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.label("Nombre");
        ui.add(egui::TextEdit::singleline(&mut f.name).desired_width(fw));
        ui.end_row();
        ui.label("IP / host");
        ui.add(egui::TextEdit::singleline(&mut f.host).desired_width(fw));
        ui.end_row();
        ui.label("Puerto ONVIF");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut f.onvif_port).desired_width(70.0));
            let t = if app.detect_pending { "Buscando…" } else { "Detectar" };
            if ui.add_enabled(!app.detect_pending, egui::Button::new(t)).on_hover_text("Prueba los puertos ONVIF habituales (80, 8899, 8999…) y WS-Discovery").clicked() {
                detect = true;
            }
        });
        ui.end_row();
        ui.label("Usuario");
        ui.add(egui::TextEdit::singleline(&mut f.user).desired_width(fw));
        ui.end_row();
        ui.label("Contraseña");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut f.pass).password(!app.show_pass).desired_width(fw - 52.0));
            ui.toggle_value(&mut app.show_pass, "ver");
        });
        ui.end_row();
        ui.label("Puerto RTSP");
        ui.add(egui::TextEdit::singleline(&mut f.rtsp_port).desired_width(70.0));
        ui.end_row();
        ui.label("Plantilla RTSP");
        let cur = app.form_template.map(|i| RTSP_TEMPLATES[i].0).unwrap_or(CUSTOM_TEMPLATE);
        egui::ComboBox::from_id_salt("plantilla").selected_text(cur).width(fw).show_ui(ui, |ui| {
            for (i, (n, _, _)) in RTSP_TEMPLATES.iter().enumerate() {
                if ui.selectable_label(app.form_template == Some(i), *n).clicked() {
                    app.form_template = Some(i);
                    f.apply_template(i);
                }
            }
            if ui.selectable_label(app.form_template.is_none(), CUSTOM_TEMPLATE).clicked() {
                app.form_template = None;
            }
        });
        ui.end_row();
        ui.label("Ruta principal");
        if ui.add(egui::TextEdit::singleline(&mut f.rtsp_main).hint_text("vacío = pedirla por ONVIF").desired_width(fw)).changed() {
            app.form_template = crate::config_glue::template_for(&f.rtsp_main, &f.rtsp_sub);
        }
        ui.end_row();
        ui.label("Ruta secundaria");
        if ui.add(egui::TextEdit::singleline(&mut f.rtsp_sub).hint_text("vacío = pedirla por ONVIF").desired_width(fw)).changed() {
            app.form_template = crate::config_glue::template_for(&f.rtsp_main, &f.rtsp_sub);
        }
        ui.end_row();
        ui.label("URL de foto");
        ui.add(egui::TextEdit::singleline(&mut f.snap_url).hint_text("vacío = ONVIF o fotograma actual").desired_width(fw));
        ui.end_row();
        ui.label("Canal PTZ");
        egui::ComboBox::from_id_salt("canal").selected_text(backend_label(f.backend)).width(fw).show_ui(ui, |ui| {
            for (k, n, d) in BACKENDS {
                ui.selectable_value(&mut f.backend, *k, *n).on_hover_text(*d);
            }
        });
        ui.end_row();
        ui.label("Puerto DVRIP");
        ui.add(egui::TextEdit::singleline(&mut f.dvrip_port).desired_width(70.0));
        ui.end_row();
        ui.label("Puerto HTTP");
        ui.add(egui::TextEdit::singleline(&mut f.http_port).desired_width(70.0));
        ui.end_row();
    });
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut f.rtsp_udp, "RTSP por UDP");
        ui.checkbox(&mut f.invert_pan, "Invertir pan");
        ui.checkbox(&mut f.invert_tilt, "Invertir tilt");
    });
    ui.label(weak("{user} y {pass} en las rutas se sustituyen por las credenciales."));
    if detect {
        app.detect_onvif();
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let w = (ui.available_width() - 8.0) / 2.0;
        let apply = egui::Button::new(RichText::new("Aplicar y conectar").strong()).fill(theme::ACCENT);
        if ui.add_sized([w, 34.0], apply).clicked() {
            match app.form.to_profile() {
                Ok(p) => {
                    upsert_camera(&mut app.cfg, p.clone());
                    app.connect_profile(p);
                }
                Err(e) => app.err(e),
            }
        }
        if ui.add_sized([w, 34.0], egui::Button::new("Guardar cámara")).clicked() {
            match app.form.to_profile() {
                Ok(p) => {
                    let name = p.name.clone();
                    let active = p.name == app.session.profile.name;
                    upsert_camera(&mut app.cfg, p.clone());
                    if !active {
                        // Guardar otra cámara no cambia la que está conectada.
                        app.cfg.last = Some(app.session.profile.clone());
                    }
                    app.mark_cfg_dirty();
                    app.msg(format!("Cámara «{name}» guardada"));
                }
                Err(e) => app.err(e),
            }
        }
    });
}

/// Etiquetas de la columna izquierda del formulario (para medir su ancho).
const FORM_LABELS: &[&str] = &[
    "Nombre", "IP / host", "Puerto ONVIF", "Usuario", "Contraseña", "Puerto RTSP", "Plantilla RTSP",
    "Ruta principal", "Ruta secundaria", "URL de foto", "Canal PTZ", "Puerto DVRIP", "Puerto HTTP",
];
