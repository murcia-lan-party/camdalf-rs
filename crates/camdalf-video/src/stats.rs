//! Estadísticas y avisos para el operador.

use crate::decoder::{Codec, DecoderKind};

#[derive(Clone, Debug, PartialEq, Default)]
pub enum VideoState {
    #[default]
    Stopped,
    Connecting,
    Playing,
    /// Esperando para reintentar (intento n, ms hasta el próximo).
    Reconnecting { attempt: u32, in_ms: u64 },
    /// Error que no se arregla reintentando (p. ej. códec sin decodificador).
    Error,
}

/// Instantánea barata de las estadísticas (se clona entera).
#[derive(Clone, Debug, Default)]
pub struct VideoStats {
    pub state: VideoState,
    /// Estado legible en español ("Conectando…", "Reproduciendo", "Error: …").
    pub state_text: String,
    pub last_error: Option<String>,
    pub transport: &'static str,
    pub codec: Option<Codec>,
    pub width: u32,
    pub height: u32,
    /// Fotogramas recibidos por segundo (último segundo).
    pub fps: f32,
    pub bitrate_kbps: f32,
    pub decoder: Option<DecoderKind>,
    /// Nombre del decodificador libavcodec (h264, hevc, libopenh264).
    pub decoder_name: String,
    /// Profundidad de bits del flujo (8 o 10).
    pub source_bits: u8,
    /// Llegada del último paquete -> imagen NV12 en RAM (ventana de ~1 s).
    pub recv_to_decoded_avg_ms: f32,
    pub recv_to_decoded_max_ms: f32,
    /// Sólo decodificación + descarga, sin la espera en cola.
    pub decode_avg_ms: f32,
    pub frames_received: u64,
    pub frames_decoded: u64,
    /// Descartados por ir atrasados o por esperar un fotograma clave
    /// (incluye los recibidos antes del primer clave al conectar).
    pub frames_dropped: u64,
    /// Perdidos en la red (según retina).
    pub frames_lost: u64,
    pub keyframe_interval_frames: Option<u32>,
    pub keyframe_interval_secs: Option<f32>,
    pub b_frames: bool,
    /// Reordenación declarada en el SPS por la cámara.
    pub declared_reorder: Option<u32>,
    /// Imágenes que retiene el decodificador ahora mismo (0 es lo ideal).
    pub decoder_reorder_delay: i32,
    /// SPS reescrito para no retener imágenes.
    pub sps_patched: bool,
    pub reconnects: u32,
    /// Fuera del runtime Flatpak (sin VAAPI H.264/H.265 en Fedora).
    pub outside_flatpak: bool,
    /// No hay decodificador para el códec de la cámara.
    pub codec_unavailable: bool,
}

impl VideoStats {
    /// Avisos útiles para el operador, en español, de mayor a menor importancia.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        if self.codec_unavailable {
            if self.codec == Some(Codec::H265) {
                w.push(
                    "La cámara envía H.265 y este sistema no puede decodificarlo: lanza Camdalf con el \
                     lanzador Flatpak (runtime org.freedesktop.Platform 26.08) o cambia la cámara a H.264."
                        .into(),
                );
            } else {
                w.push("No hay decodificador para el códec de la cámara.".into());
            }
        }
        if self.decoder == Some(DecoderKind::Software) {
            let extra = if self.outside_flatpak {
                " Lánzalo con el lanzador Flatpak para usar VAAPI."
            } else {
                ""
            };
            w.push(format!("Decodificando por software (más CPU y algo más de retardo).{extra}"));
        }
        if let Some(s) = self.keyframe_interval_secs {
            if s > 2.05 {
                w.push(format!(
                    "Intervalo de fotogramas clave de {s:.1} s: bájalo a 1 s (GOP = fps) en la cámara \
                     para que la imagen aparezca antes al conectar y se recupere antes tras un corte."
                ));
            }
        }
        if self.b_frames {
            w.push(
                "La cámara envía B-frames, que obligan a esperar fotogramas: usa perfil Baseline/Main \
                 sin B-frames y desactiva H.264+/H.265+/Smart Codec."
                    .into(),
            );
        }
        if self.decoder_reorder_delay > 0 && !self.b_frames {
            w.push(format!(
                "El decodificador retiene {} fotograma(s) por reordenación declarada en el SPS.",
                self.decoder_reorder_delay
            ));
        }
        if self.width > 1920 || self.height > 1080 {
            w.push(format!(
                "Stream de {}x{}: para el directo usa 1080p o menos (4K añade ~10 ms por fotograma y más ancho de banda).",
                self.width, self.height
            ));
        }
        if self.frames_lost > 0 {
            let hint = if self.transport == "UDP" { " Prueba con TCP." } else { "" };
            w.push(format!("Se han perdido {} fotogramas en la red.{hint}", self.frames_lost));
        }
        if self.state == VideoState::Playing && self.fps > 0.0 && self.fps < 20.0 {
            w.push(format!(
                "Sólo llegan {:.0} fps: revisa obturación lenta/modo nocturno o el límite de fps de la cámara.",
                self.fps
            ));
        }
        w
    }

    pub fn latency_line(&self) -> String {
        format!(
            "red→imagen {:.1} ms (máx {:.1}) · decodificar {:.1} ms",
            self.recv_to_decoded_avg_ms, self.recv_to_decoded_max_ms, self.decode_avg_ms
        )
    }
}
