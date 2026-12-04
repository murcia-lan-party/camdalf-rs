//! Pestaña OBS: salida de vídeo PipeWire, obs-websocket, tally y escenas.

use super::{section, theme, weak};
use crate::app::CamdalfApp;
use camdalf_obs::DEFAULT_PIPEWIRE_NODE;
use egui::{RichText, Ui};

pub fn tab(app: &mut CamdalfApp, ui: &mut Ui) {
    section(ui, "Vídeo hacia OBS (PipeWire)");
    let mut pw = app.cfg.obs.pipewire_camera;
    if ui.checkbox(&mut pw, "Publicar como cámara PipeWire «Camdalf»").changed() {
        app.set_pipewire_output(pw);
    }
    match &app.obs_out_status {
        Some(s) => {
            let (c, t) = if s.consumer_connected {
                (theme::OK, "OBS conectado al vídeo".to_string())
            } else if s.running {
                (theme::WARN, "Esperando a que OBS se conecte".to_string())
            } else {
                (theme::ERR, "Detenida".to_string())
            };
            super::dot_label(ui, c, t);
            ui.label(weak(&s.state_text));
            if s.width > 0 {
                ui.label(weak(format!(
                    "{}x{} {:?} · enviados {} · saltados {}",
                    s.width,
                    s.height,
                    s.format.unwrap_or_default(),
                    s.frames_sent,
                    s.frames_skipped
                )));
            }
            if let Some(e) = &s.error {
                ui.label(RichText::new(e).color(theme::ERR).size(12.5));
            }
        }
        None => {
            ui.label(weak("Desactivada"));
        }
    }

    section(ui, "Control de OBS (obs-websocket)");
    let f = &mut app.obs_form;
    let mut apply = false;
    apply |= ui.checkbox(&mut f.enabled, "Conectar con OBS").changed();
    let labels = ["Equipo", "Puerto", "Contraseña", "Fuente en OBS"];
    let lw = super::label_col_width(ui, &labels);
    let fw = (ui.available_width() - lw - 8.0).max(120.0);
    egui::Grid::new("obs_form").num_columns(2).spacing([8.0, 6.0]).min_col_width(lw).show(ui, |ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.label("Equipo");
        ui.add(egui::TextEdit::singleline(&mut f.host).desired_width(fw));
        ui.end_row();
        ui.label("Puerto");
        let mut port = f.port.to_string();
        if ui.add(egui::TextEdit::singleline(&mut port).desired_width(70.0)).changed() {
            if let Ok(p) = port.trim().parse() {
                f.port = p;
            }
        }
        ui.end_row();
        ui.label("Contraseña");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut f.password).password(!app.obs_show_pass).desired_width(fw - 52.0));
            ui.toggle_value(&mut app.obs_show_pass, "ver");
        });
        ui.end_row();
        ui.label("Fuente en OBS");
        ui.add(egui::TextEdit::singleline(&mut f.source_name).desired_width(fw)).on_hover_text("Nombre de la fuente de esta cámara en OBS (para el tally)");
        ui.end_row();
    });
    ui.horizontal(|ui| {
        if ui.button("Aplicar").clicked() {
            apply = true;
        }
        if ui.button("Reconectar").clicked() {
            app.obs.reconnect_now();
        }
    });
    if apply {
        app.apply_obs_settings();
    }
    let snap = app.obs_snap.clone();
    let c = if snap.status.is_connected() { theme::OK } else { theme::TEXT_WEAK };
    super::dot_label(ui, c, snap.status.describe());

    if snap.status.is_connected() {
        section(ui, "Tally");
        let t = snap.tally;
        let (col, txt) = match t.source_found {
            Some(false) => (theme::WARN, format!("La fuente «{}» no existe en OBS", app.cfg.obs.source_name)),
            None => (theme::TEXT_WEAK, "Sincronizando…".to_string()),
            Some(true) if t.program => (theme::PROGRAM, "EN PROGRAMA (rojo)".to_string()),
            Some(true) if t.preview() => (theme::PREVIEW, "EN VISTA PREVIA (verde)".to_string()),
            Some(true) => (theme::TEXT_WEAK, "Fuera de antena".to_string()),
        };
        ui.label(RichText::new(txt).strong().color(col));
        if ui.button("Crear la fuente en OBS").on_hover_text("Añade a la escena actual un «Dispositivo de captura de vídeo (PipeWire)» con el vídeo de Camdalf").clicked() {
            app.obs.create_source(DEFAULT_PIPEWIRE_NODE);
        }

        section(ui, "Escenas y presets");
        let mut block = app.cfg.obs.block_recall_on_program;
        if ui.checkbox(&mut block, "No mover la cámara si está en programa").changed() {
            app.cfg.obs.block_recall_on_program = block;
            app.obs_form.block_recall_on_program = block;
            app.mark_cfg_dirty();
        }
        ui.label(weak(if snap.studio_mode {
            "Modo estudio: al poner una escena en vista previa la cámara va a su preset antes del corte."
        } else {
            "Sin modo estudio: el preset se recupera al cambiar de escena (activa el modo estudio en OBS para encuadrar antes del corte)."
        }));
        let presets = app.ptz_state.presets.clone();
        let mut changed = false;
        egui::Grid::new("escenas").num_columns(3).spacing([6.0, 4.0]).striped(true).show(ui, |ui| {
            for sc in &snap.scenes {
                let prog = snap.program_scene.as_deref() == Some(sc.as_str());
                let prev = snap.preview_scene.as_deref() == Some(sc.as_str());
                let col = if prog {
                    theme::PROGRAM
                } else if prev {
                    theme::PREVIEW
                } else {
                    theme::TEXT
                };
                ui.add(egui::Label::new(RichText::new(sc).color(col)).truncate());
                let cur = app.cfg.obs.scene_presets.get(sc).cloned();
                let label = cur
                    .as_ref()
                    .map(|t| presets.iter().find(|p| &p.token == t).map(|p| p.name.clone()).unwrap_or_else(|| t.clone()))
                    .unwrap_or_else(|| "—".into());
                egui::ComboBox::from_id_salt(("escena", sc)).selected_text(label).width(110.0).show_ui(ui, |ui| {
                    if ui.selectable_label(cur.is_none(), "— (ninguno)").clicked() {
                        app.cfg.obs.scene_presets.remove(sc);
                        changed = true;
                    }
                    for p in &presets {
                        let n = if p.name.is_empty() { p.token.clone() } else { p.name.clone() };
                        if ui.selectable_label(cur.as_deref() == Some(p.token.as_str()), n).clicked() {
                            app.cfg.obs.scene_presets.insert(sc.clone(), p.token.clone());
                            changed = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if snap.studio_mode && ui.small_button("Previa").clicked() {
                        app.obs.set_preview_scene(sc);
                    }
                    if ui.small_button("Programa").clicked() {
                        app.obs.set_program_scene(sc);
                    }
                });
                ui.end_row();
            }
        });
        if changed {
            app.obs_form.scene_presets = app.cfg.obs.scene_presets.clone();
            app.obs.update_settings(app.cfg.obs.clone());
            app.mark_cfg_dirty();
        }
        if snap.studio_mode {
            let b = egui::Button::new(RichText::new("Transición  (vista previa a programa)").strong());
            if ui.add_sized([ui.available_width(), 32.0], b).clicked() {
                app.obs.transition();
            }
        }
    }

    section(ui, "Cómo configurarlo en OBS");
    egui::CollapsingHeader::new("Instrucciones").default_open(!snap.status.is_connected()).show(ui, |ui| {
        ui.label(RichText::new("Vídeo:").strong());
        ui.label("1. Deja activada «Publicar como cámara PipeWire» aquí arriba.");
        ui.label("2. En OBS: Fuentes, botón +, «Dispositivo de captura de vídeo (PipeWire)».");
        ui.label("3. En «Dispositivo» elige «Camdalf». O pulsa «Crear la fuente en OBS» cuando OBS esté conectado.");
        ui.add_space(4.0);
        ui.label(RichText::new("Control y tally:").strong());
        ui.label("1. En OBS: Herramientas > Ajustes del servidor WebSocket.");
        ui.label("2. Marca «Activar servidor WebSocket», puerto 4455; copia la contraseña con «Mostrar información de conexión».");
        ui.label("3. Aquí: activa «Conectar con OBS», pega la contraseña y pulsa Aplicar.");
        ui.label("4. «Fuente en OBS» debe ser el nombre exacto de la fuente de esta cámara.");
        ui.add_space(4.0);
        ui.label(weak("Plan B: captura la ventana de Camdalf en vista limpia (F11), sin superposiciones."));
    });
}
