//! Interfaz: panel lateral con pestañas, barra de estado y vídeo.

pub mod connection;
pub mod control;
pub mod diag;
pub mod focus;
pub mod obs;
pub mod status;
pub mod theme;
pub mod video;

use crate::app::{CamdalfApp, FrameInput, Tab};
use egui::{Color32, CornerRadius, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

pub const SIDE_WIDTH: f32 = 396.0;

/// Devuelve el rectángulo que ocupa el panel.
pub fn side_panel(app: &mut CamdalfApp, ui: &mut Ui, fi: &mut FrameInput) -> egui::Rect {
    egui::Panel::right("lateral")
        .resizable(false)
        .default_size(SIDE_WIDTH)
        .size_range(SIDE_WIDTH..=SIDE_WIDTH)
        .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(egui::Margin::symmetric(12, 10)))
        .show(ui, |ui| {
            tabs(app, ui);
            ui.add_space(6.0);
            let mut sa = egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt(app.tab.label());
            if let Some(o) = app.side_scroll.take() {
                sa = sa.vertical_scroll_offset(o);
            }
            sa.show(ui, |ui| {
                let w = ui.available_width() - 8.0;
                ui.set_width(w);
                ui.set_max_width(w);
                // Nada puede ensanchar el panel: los textos largos se parten.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                match app.tab {
                    Tab::Control => control::tab(app, ui, fi),
                    Tab::Enfoque => focus::tab(app, ui, fi),
                    Tab::Conexion => connection::tab(app, ui),
                    Tab::Obs => obs::tab(app, ui),
                    Tab::Diagnostico => diag::tab(app, ui),
                }
                ui.add_space(12.0);
            });
        })
        .response
        .rect
}

fn tabs(app: &mut CamdalfApp, ui: &mut Ui) {
    let n = Tab::ALL.len() as f32;
    let gap = 3.0;
    let w = (ui.available_width() - gap * (n - 1.0)) / n;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.spacing_mut().button_padding.x = 2.0;
        for t in Tab::ALL {
            let sel = app.tab == t;
            let text = RichText::new(t.label()).size(13.0).color(if sel { theme::TEXT } else { theme::TEXT_WEAK });
            let r = ui.add_sized([w, 30.0], egui::Button::selectable(sel, text));
            if r.clicked() {
                app.tab = t;
            }
        }
    });
}

/// Cabecera de sección discreta.
pub fn section(ui: &mut Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(title.to_uppercase()).size(11.5).strong().color(theme::TEXT_WEAK));
    ui.add_space(2.0);
}

/// Botón que actúa mientras se mantiene pulsado. Devuelve true si está pulsado
/// en este fotograma (incluido el fotograma de la pulsación).
pub fn hold_button(ui: &mut Ui, text: &str, size: Vec2) -> bool {
    let r = ui.add_sized(size, egui::Button::new(RichText::new(text).size(14.5)).sense(Sense::click_and_drag()));
    r.is_pointer_button_down_on()
}

/// Casilla de la cruceta con su flecha dibujada (sin depender de glifos).
pub fn pad_cell(ui: &mut Ui, size: f32, d: (i8, i8)) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click_and_drag());
    let down = resp.is_pointer_button_down_on();
    let fill = if down {
        theme::ACCENT
    } else if resp.hovered() {
        theme::WIDGET_HOVER
    } else {
        theme::WIDGET
    };
    let p = ui.painter();
    p.rect(rect.shrink(1.0), CornerRadius::same(8), fill, Stroke::new(1.0, theme::BORDER), StrokeKind::Inside);
    let c = rect.center();
    let col = if down { Color32::WHITE } else { theme::TEXT };
    if d == (0, 0) {
        p.rect_filled(egui::Rect::from_center_size(c, Vec2::splat(size * 0.28)), CornerRadius::same(3), theme::STOP);
    } else {
        let (tail, head) = arrow_geometry(c, size, d);
        p.line_segment([tail, head_base(&head)], Stroke::new(size * 0.075, col));
        p.add(egui::Shape::convex_polygon(head.to_vec(), col, Stroke::NONE));
    }
    resp
}

fn head_base(head: &[egui::Pos2; 3]) -> egui::Pos2 {
    head[1] + (head[2] - head[1]) * 0.5
}

/// Geometría de la flecha de una casilla: (cola del astil, [punta, base1, base2]).
/// `d` es (pan, tilt) con tilt>0 = arriba; en pantalla y crece hacia abajo.
pub(crate) fn arrow_geometry(c: egui::Pos2, size: f32, d: (i8, i8)) -> (egui::Pos2, [egui::Pos2; 3]) {
    let u = egui::vec2(d.0 as f32, -(d.1 as f32)).normalized();
    let perp = egui::vec2(-u.y, u.x);
    let tip = c + u * size * 0.27;
    let base = c + u * size * 0.03;
    let tail = c - u * size * 0.25;
    (tail, [tip, base + perp * size * 0.14, base - perp * size * 0.14])
}

/// Punto de color + texto.
pub fn dot_label(ui: &mut Ui, color: Color32, text: impl Into<String>) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 4.5, color);
        ui.label(text.into());
    });
}

/// Etiqueta de la primera columna de una tabla: nunca se parte.
pub fn key(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend));
}

/// Ancho de la columna de etiquetas: el de la etiqueta más larga.
pub fn label_col_width(ui: &Ui, labels: &[&str]) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    labels
        .iter()
        .map(|l| ui.painter().layout_no_wrap(l.to_string(), font.clone(), Color32::WHITE).size().x)
        .fold(0.0, f32::max)
        .ceil()
}

/// Resume un texto de estado de vídeo: quita el detalle técnico final entre
/// paréntesis (el error en inglés de la biblioteca), que va al registro.
pub fn summary_text(s: &str) -> &str {
    let t = s.trim_end();
    if !t.ends_with(')') {
        return t;
    }
    let mut depth = 0i32;
    for (i, ch) in t.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    let inner = &t[i + 1..t.len() - 1];
                    // Sólo se quita si parece detalle técnico (no «(intento 3)»).
                    if inner.len() > 24 {
                        return t[..i].trim_end();
                    }
                    return t;
                }
            }
            _ => {}
        }
    }
    t
}

/// Nombre de canal acortado para tablas.
pub fn status_short(label: &str) -> String {
    label.split(" (").next().unwrap_or(label).to_string()
}

pub fn weak(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).size(12.0).color(theme::TEXT_WEAK)
}

pub fn help_modal(app: &mut CamdalfApp, ctx: &egui::Context) {
    if !app.help_open {
        return;
    }
    let r = egui::Modal::new(egui::Id::unique("camdalf-ayuda")).show(ctx, |ui| {
        ui.set_width(560.0);
        ui.heading("Atajos y mandos");
        ui.add_space(6.0);
        egui::Grid::new("ayuda_grid").num_columns(2).spacing([18.0, 6.0]).striped(true).show(ui, |ui| {
            for (k, a) in crate::input::KEY_HELP {
                ui.label(RichText::new(*k).strong());
                ui.label(*a);
                ui.end_row();
            }
        });
        ui.add_space(8.0);
        ui.label(weak(
            "Mando: palanca izquierda mueve, gatillos zoom, LB/RB foco cerca/lejos, A enfocar ahora, \
             B parar, cruceta presets 1–4, Start posición inicial.",
        ));
        ui.label(weak("Las teclas no actúan mientras escribes en un campo de texto."));
        ui.add_space(8.0);
        if ui.button("Cerrar").clicked() {
            app.help_open = false;
        }
    });
    if r.should_close() {
        app.help_open = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_point_their_way() {
        let c = egui::pos2(100.0, 100.0);
        for dx in -1i8..=1 {
            for dy in -1i8..=1 {
                if (dx, dy) == (0, 0) {
                    continue;
                }
                let (tail, head) = arrow_geometry(c, 66.0, (dx, dy));
                let tip = head[0] - c;
                // Pantalla: x a la derecha, y hacia abajo; tilt>0 = arriba.
                assert_eq!(tip.x.signum() as i8 * (tip.x.abs() > 1e-3) as i8, dx, "{dx},{dy}");
                assert_eq!((-tip.y).signum() as i8 * (tip.y.abs() > 1e-3) as i8, dy, "{dx},{dy}");
                // La punta es el vértice más lejano del centro y la cola va al lado opuesto.
                for b in &head[1..] {
                    assert!((*b - c).length() < tip.length());
                }
                assert!((tail - c).dot(tip) < 0.0);
            }
        }
    }

    #[test]
    fn summary_drops_raw_detail() {
        let s = "Reconectando (intento 5): conexión rechazada: ¿puerto RTSP correcto? (Unable to connect to RTSP server: Connection refused (os error 111))";
        assert_eq!(summary_text(s), "Reconectando (intento 5): conexión rechazada: ¿puerto RTSP correcto?");
        assert_eq!(summary_text("Reproduciendo"), "Reproduciendo");
        assert_eq!(summary_text("Conectando (intento 2)"), "Conectando (intento 2)");
    }
}
