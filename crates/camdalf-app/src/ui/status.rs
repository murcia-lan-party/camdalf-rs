//! Barra de estado: lo imprescindible de un vistazo.

use super::theme;
use crate::app::CamdalfApp;
use camdalf_ptz::ConnStatus;
use egui::{Color32, RichText, Ui};
use std::time::{Duration, Instant};

fn sep(ui: &mut Ui) {
    ui.separator();
}

fn badge(ui: &mut Ui, text: &str, fill: Color32) {
    egui::Frame::new().fill(fill).corner_radius(4).inner_margin(egui::Margin::symmetric(6, 1)).show(ui, |ui| {
        ui.label(RichText::new(text).size(12.0).strong().color(Color32::WHITE));
    });
}

/// Devuelve el rectángulo que ocupa la barra.
pub fn status_bar(app: &mut CamdalfApp, ui: &mut Ui) -> egui::Rect {
    egui::Panel::bottom("estado")
        .resizable(false)
        .exact_size(28.0)
        .frame(egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin::symmetric(10, 3)))
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                let st = &app.ptz_state;
                let (col, txt) = match &st.status {
                    ConnStatus::Connected => (theme::OK, app.session.profile.name.clone()),
                    ConnStatus::Connecting { .. } => (theme::WARN, st.status.label()),
                    ConnStatus::Reconnecting { .. } => (theme::ERR, st.status.label()),
                    _ => (theme::TEXT_WEAK, st.status.label()),
                };
                super::dot_label(ui, col, txt);
                if let Some(d) = &st.device {
                    sep(ui);
                    let fw = if d.firmware.is_empty() { String::new() } else { format!(" · {}", d.firmware) };
                    ui.label(RichText::new(format!("{}{fw}", d.model)).size(12.5).color(theme::TEXT_WEAK));
                }
                if let Some(b) = st.active_backend {
                    sep(ui);
                    ui.label(RichText::new(format!("PTZ {}", short_backend(b))).size(12.5));
                    ui.label(RichText::new(format!("RTT {:.0} ms", st.rtt.avg_ms)).size(12.5));
                }
                sep(ui);
                match &app.vstats {
                    Some(v) if v.width > 0 => {
                        ui.label(RichText::new(format!("{:.0} fps", v.fps)).size(12.5));
                        ui.label(RichText::new(format!("dec {:.1} ms", v.recv_to_decoded_avg_ms)).size(12.5));
                        if let Some(d) = v.decoder {
                            let c = if d == camdalf_video::DecoderKind::Vaapi { theme::TEXT } else { theme::WARN };
                            ui.label(RichText::new(d.label()).size(12.5).color(c));
                        }
                    }
                    Some(v) => {
                        ui.label(RichText::new(super::summary_text(&v.state_text)).size(12.5).color(theme::WARN))
                            .on_hover_text("Detalle en Diagnóstico → Registro");
                    }
                    None => {
                        ui.label(RichText::new("sin vídeo").size(12.5).color(theme::TEXT_WEAK));
                    }
                }
                let snap = app.obs_snap.clone();
                if snap.status.is_connected() {
                    sep(ui);
                    if snap.tally.program {
                        badge(ui, "EN PROGRAMA", theme::PROGRAM);
                    } else if snap.tally.preview() {
                        badge(ui, "VISTA PREVIA", theme::PREVIEW);
                    } else {
                        ui.label(RichText::new("OBS").size(12.5).color(theme::TEXT_WEAK));
                    }
                }
                if let Some(o) = &app.obs_out_status {
                    if o.consumer_connected {
                        ui.label(RichText::new("OBS recibe").size(12.5).color(theme::OK))
                            .on_hover_text("OBS está recibiendo el vídeo por PipeWire");
                    }
                }
                if app.lagtest.running() {
                    sep(ui);
                    badge(ui, "PRUEBA DE RETARDO", theme::ACCENT);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("?").on_hover_text("Atajos (F1)").clicked() {
                        app.help_open = true;
                    }
                    let msg = app
                        .status_msg
                        .as_ref()
                        .filter(|(t, _, _)| Instant::now().duration_since(*t) < Duration::from_secs(10))
                        .map(|(_, m, e)| (m.clone(), *e))
                        .or_else(|| st.last_error.as_ref().map(|e| (format!("Cámara: {}", e.message), true)));
                    if let Some((m, is_err)) = msg {
                        let c = if is_err { theme::ERR } else { theme::TEXT_WEAK };
                        ui.add(egui::Label::new(RichText::new(m).size(12.5).color(c)).truncate());
                    }
                });
            });
        })
        .response
        .rect
}

pub fn short_backend(b: camdalf_ptz::ActiveBackend) -> &'static str {
    match b {
        camdalf_ptz::ActiveBackend::Onvif => "ONVIF",
        camdalf_ptz::ActiveBackend::Dvrip => "DVRIP",
        camdalf_ptz::ActiveBackend::FormCgi => "/form",
        camdalf_ptz::ActiveBackend::DahuaCgi => "Dahua CGI",
    }
}
