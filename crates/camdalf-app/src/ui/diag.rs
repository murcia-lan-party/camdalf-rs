//! Pestaña Diagnóstico: RTT, canal, codificadores, decodificadores, prueba
//! de retardo y registro.

use super::{section, theme, weak};
use crate::app::CamdalfApp;
use crate::util::{hms, min_med_max};
use camdalf_ptz::Command;
use egui::{RichText, Ui};
use tracing::Level;

fn kv(ui: &mut Ui, k: &str, v: impl Into<String>) {
    ui.add(egui::Label::new(RichText::new(k).color(theme::TEXT_WEAK)).wrap_mode(egui::TextWrapMode::Extend));
    ui.label(v.into());
    ui.end_row();
}

pub fn tab(app: &mut CamdalfApp, ui: &mut Ui) {
    lag_test(app, ui);

    section(ui, "Control PTZ");
    let st = app.ptz_state.clone();
    egui::Grid::new("diag_ptz").num_columns(2).spacing([10.0, 3.0]).show(ui, |ui| {
        kv(ui, "Estado", st.status.label());
        kv(ui, "Canal", st.active_backend.map(|b| b.label()).unwrap_or("—"));
        kv(ui, "Puerto ONVIF", st.onvif_port.to_string());
        kv(ui, "RTT última", format!("{:.1} ms", st.rtt.last_ms));
        kv(ui, "RTT media", format!("{:.1} ms", st.rtt.avg_ms));
        kv(ui, "Parada", format!("{:.1} ms", st.rtt.last_stop_ms));
        kv(ui, "Muestras", st.rtt.samples.to_string());
        if let Some(d) = &st.device {
            kv(ui, "Fabricante", &d.manufacturer);
            kv(ui, "Modelo", &d.model);
            kv(ui, "Firmware", &d.firmware);
        }
    });
    if !st.backend_reason.is_empty() {
        ui.label(weak(format!("Por qué este canal: {}", st.backend_reason)));
    }

    section(ui, "Codificadores de la cámara");
    if st.encoders.is_empty() {
        ui.label(weak("Sin datos (ONVIF no los informa o no hay conexión)"));
    }
    egui::Grid::new("diag_enc").num_columns(5).spacing([8.0, 4.0]).striped(true).show(ui, |ui| {
        if !st.encoders.is_empty() {
            for h in ["Perfil", "Formato", "fps", "GOP", ""] {
                ui.add(egui::Label::new(RichText::new(h).size(12.0).color(theme::TEXT_WEAK)).wrap_mode(egui::TextWrapMode::Extend));
            }
            ui.end_row();
        }
        for e in &st.encoders {
            ui.add(egui::Label::new(RichText::new(if e.name.is_empty() { &e.token } else { &e.name }).size(12.5)).truncate());
            ui.add(egui::Label::new(RichText::new(format!("{} {}x{}", e.encoding, e.width, e.height)).size(12.5)).wrap_mode(egui::TextWrapMode::Extend));
            ui.label(e.fps.map(|f| f.to_string()).unwrap_or_else(|| "?".into()));
            let gop_ok = matches!((e.gov_length, e.fps), (Some(g), Some(f)) if g <= f);
            ui.label(
                RichText::new(e.gov_length.map(|g| g.to_string()).unwrap_or_else(|| "?".into()))
                    .color(if gop_ok { theme::TEXT } else { theme::WARN }),
            );
            let can = e.fps.is_some() && !gop_ok;
            if ui
                .add_enabled(can, egui::Button::new(RichText::new("GOP = fps").size(12.0)))
                .on_hover_text("Pone el intervalo de fotogramas clave a 1 s: la imagen aparece y se recupera antes")
                .clicked()
            {
                if let Some(f) = e.fps {
                    app.ptz_command(
                        Command::SetEncoder { token: e.token.clone(), gov_length: Some(f), fps: None },
                        &format!("Codificador {}: GOP = {f}", e.token),
                    );
                }
            }
            ui.end_row();
        }
    });
    if let Some(r) = &st.encoder_result {
        ui.label(RichText::new(r).size(12.5).color(theme::OK));
    }

    section(ui, "Vídeo");
    if let Some(v) = app.vstats.clone() {
        egui::Grid::new("diag_vid").num_columns(2).spacing([10.0, 3.0]).show(ui, |ui| {
            kv(ui, "Estado", super::summary_text(&v.state_text));
            kv(ui, "Transporte", v.transport);
            kv(ui, "Formato", format!("{} {}x{} · {} bits", v.codec.map(|c| c.name()).unwrap_or("?"), v.width, v.height, v.source_bits));
            kv(ui, "Decodificador", format!("{} ({})", v.decoder.map(|d| d.label()).unwrap_or("?"), v.decoder_name));
            kv(ui, "fps recibidos / mostrados", format!("{:.1} / {:.0}", v.fps, app.presented_fps));
            kv(ui, "Bitrate", format!("{:.0} kbit/s", v.bitrate_kbps));
            kv(ui, "Red a imagen", format!("{:.1} ms (máx {:.1})", v.recv_to_decoded_avg_ms, v.recv_to_decoded_max_ms));
            kv(ui, "Decodificar", format!("{:.1} ms", v.decode_avg_ms));
            kv(
                ui,
                "Fotogramas clave",
                match (v.keyframe_interval_frames, v.keyframe_interval_secs) {
                    (Some(n), Some(s)) => format!("cada {n} ({s:.1} s)"),
                    _ => "?".into(),
                },
            );
            kv(ui, "B-frames / retención", format!("{} / {}", if v.b_frames { "sí" } else { "no" }, v.decoder_reorder_delay));
            kv(ui, "Recibidos / decodificados", format!("{} / {}", v.frames_received, v.frames_decoded));
            kv(ui, "Descartados / perdidos", format!("{} / {}", v.frames_dropped, v.frames_lost));
            kv(ui, "Reconexiones", v.reconnects.to_string());
        });
        for w in v.warnings() {
            ui.label(RichText::new(w).size(12.5).color(theme::WARN));
        }
        if let Some(e) = &v.last_error {
            ui.label(RichText::new(e).size(12.5).color(theme::ERR));
        }
    } else {
        ui.label(weak("Sin sesión de vídeo"));
    }
    if ui.button("Reiniciar vídeo").clicked() {
        app.session.restart_video();
    }

    section(ui, "Decodificadores de este equipo");
    match &app.decode_caps {
        Some(c) => {
            let s = |hw: bool, sw: bool| match (hw, sw) {
                (true, true) => "VAAPI + software",
                (true, false) => "VAAPI",
                (false, true) => "sólo software",
                _ => "NO",
            };
            egui::Grid::new("diag_dec").num_columns(2).spacing([10.0, 3.0]).show(ui, |ui| {
                kv(ui, "H.264", s(c.h264_vaapi, c.h264_software));
                kv(ui, "H.265", s(c.hevc_vaapi, c.hevc_software));
                kv(ui, "libavcodec", &c.libavcodec_version);
                kv(ui, "Runtime Flatpak", if c.in_flatpak { "sí" } else { "no" });
            });
            if !c.in_flatpak {
                ui.label(RichText::new("Fuera del runtime Flatpak no hay VAAPI para H.264/H.265: usa el lanzador ./camdalf.").size(12.5).color(theme::WARN));
            }
            for n in &c.notes {
                ui.label(weak(n));
            }
        }
        None => {
            ui.label(weak("Comprobando…"));
        }
    }

    section(ui, "Pantalla y mando");
    egui::Grid::new("diag_disp").num_columns(2).spacing([10.0, 3.0]).show(ui, |ui| {
        kv(ui, "Presentación", app.present_mode.map(|m| format!("{m:?}")).unwrap_or_else(|| "por defecto".into()));
        kv(
            ui,
            "Modos admitidos",
            if app.present_supported.is_empty() {
                "?".into()
            } else {
                app.present_supported.iter().map(|m| format!("{m:?}")).collect::<Vec<_>>().join(", ")
            },
        );
        kv(ui, "Mando", app.pad_state_name.clone().or_else(|| app.pad_error.clone()).unwrap_or_else(|| "ninguno".into()));
    });
    ui.horizontal(|ui| {
        ui.label("Preferencia");
        let mut p = app.prefs.present;
        use crate::prefs::PresentPref as P;
        let a = ui.selectable_value(&mut p, P::Auto, "Auto");
        let b = ui.selectable_value(&mut p, P::Mailbox, "Mailbox");
        let c = ui.selectable_value(&mut p, P::Fifo, "Fifo");
        if a.changed() || b.changed() || c.changed() {
            app.prefs.present = p;
            app.mark_prefs_dirty();
            app.msg("Modo de presentación: se aplica al reiniciar Camdalf");
        }
    });

    section(ui, "Registro");
    let lines = crate::logbuf::global().snapshot();
    if ui.small_button("Limpiar").clicked() {
        crate::logbuf::global().clear();
    }
    egui::Frame::new().fill(egui::Color32::from_rgb(0x0e, 0x10, 0x13)).corner_radius(6).inner_margin(6).show(ui, |ui| {
        egui::ScrollArea::vertical().id_salt("registro").max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if lines.is_empty() {
                ui.label(weak("(vacío)"));
            }
            for l in lines.iter().rev().take(150) {
                let c = match l.level {
                    Level::ERROR => theme::ERR,
                    Level::WARN => theme::WARN,
                    _ => theme::TEXT_WEAK,
                };
                ui.label(RichText::new(format!("{} {}", hms(l.at), l.msg)).size(12.0).color(c));
            }
        });
    });
}

fn lag_test(app: &mut CamdalfApp, ui: &mut Ui) {
    section(ui, "Prueba de retardo de entrada");
    ui.label(weak(
        "Envía un pulso corto de pan y mide cuánto tarda la imagen en empezar a moverse. \
         Apunta a algo con detalle y no toques los mandos mientras dura.",
    ));
    let running = app.lagtest.running();
    ui.add_enabled_ui(!running, |ui| {
        egui::Grid::new("lag_cfg").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
            super::key(ui, "Repeticiones");
            if ui.add(egui::Slider::new(&mut app.prefs.lag_runs, 1..=20)).changed() {
                app.mark_prefs_dirty();
            }
            ui.end_row();
            super::key(ui, "Velocidad del pulso");
            if ui.add(egui::Slider::new(&mut app.prefs.lag_pulse_speed, 0.1..=1.0).fixed_decimals(2)).changed() {
                app.mark_prefs_dirty();
            }
            ui.end_row();
        });
    });
    ui.horizontal(|ui| {
        if !running {
            let b = egui::Button::new(RichText::new("Iniciar prueba").strong()).fill(theme::ACCENT);
            if ui.add_sized([150.0, 32.0], b).clicked() {
                app.start_lag_test();
            }
        } else if ui.add_sized([150.0, 32.0], egui::Button::new("Cancelar")).clicked() {
            app.lagtest.cancel();
            app.session.ptz.stop();
        }
    });
    ui.label(app.lagtest.describe());
    if running {
        ui.label(weak(format!("energía {:.1} · umbral {:.1}", app.lagtest.last_energy, app.lagtest.result.threshold)));
    }
    let r = &app.lagtest.result;
    if let Some((mn, md, mx)) = r.stats() {
        ui.label(RichText::new(format!("{}: mín {mn:.0} · mediana {md:.0} · máx {mx:.0} ms", r.backend)).strong().size(15.0));
        let net = min_med_max(&r.net_ms).map(|(_, m, _)| format!(" · llegada por red (mediana) {m:.0} ms")).unwrap_or_default();
        ui.label(weak(format!(
            "Medidas: {}{net}",
            r.samples_ms.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>().join(", ")
        )));
    }
    if !app.lag_history.is_empty() {
        egui::Grid::new("lag_hist").num_columns(5).spacing([10.0, 3.0]).striped(true).show(ui, |ui| {
            for h in ["Canal", "n", "mín", "mediana", "máx"] {
                ui.label(RichText::new(h).size(12.0).color(theme::TEXT_WEAK));
            }
            ui.end_row();
            for h in &app.lag_history {
                ui.label(super::status_short(&h.backend));
                ui.label(format!("{}{}", h.samples_ms.len(), if h.failures > 0 { format!(" (+{} fallos)", h.failures) } else { String::new() }));
                match h.stats() {
                    Some((a, b, c)) => {
                        ui.label(format!("{a:.0}"));
                        ui.label(RichText::new(format!("{b:.0}")).strong());
                        ui.label(format!("{c:.0}"));
                    }
                    None => {
                        ui.label("—");
                        ui.label("—");
                        ui.label("—");
                    }
                }
                ui.end_row();
            }
        });
        ui.label(weak("Cambia el canal PTZ en Conexión y repite para comparar."));
    }
}
