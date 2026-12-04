//! Decodificador libavcodec en proceso, con VAAPI cuando se puede.
//!
//! Decisiones de latencia (ver también el informe del crate):
//! - AV_CODEC_FLAG_LOW_DELAY y nunca hilos por fotograma (FF_THREAD_FRAME añade
//!   thread_count-1 fotogramas de retardo). Con VAAPI, thread_count = 1; en
//!   software sólo hilos por slice.
//! - Cada unidad de acceso se envía completa y se recogen todas las imágenes
//!   disponibles en el acto; no hay parser de libavcodec (que retiene una AU).
//! - Retención por reordenación: el decodificador H.264 de FFmpeg 8.1 ignora
//!   LOW_DELAY y retiene `has_b_frames` imágenes, que sale de
//!   `max_num_reorder_frames` del VUI del SPS. Muchas cámaras escriben ahí un
//!   valor > 0 sin usar B-frames. `crate::sps` reescribe el SPS para quitar
//!   esa restricción mientras no se observen B-frames reales.

use crate::convert;
use anyhow::{anyhow, bail, Context, Result};
use ffmpeg_sys_next as ff;
use std::ffi::CStr;
use std::os::raw::c_int;
use std::ptr;
use std::sync::Once;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::H265 => "H.265",
        }
    }
    fn id(self) -> ff::AVCodecID {
        match self {
            Codec::H264 => ff::AVCodecID::AV_CODEC_ID_H264,
            Codec::H265 => ff::AVCodecID::AV_CODEC_ID_HEVC,
        }
    }
    fn native_name(self) -> &'static CStr {
        match self {
            Codec::H264 => c"h264",
            Codec::H265 => c"hevc",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecoderKind {
    Vaapi,
    Software,
}

impl DecoderKind {
    pub fn label(self) -> &'static str {
        match self {
            DecoderKind::Vaapi => "VAAPI",
            DecoderKind::Software => "software",
        }
    }
}

/// Política de aceleración por hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HwPolicy {
    /// VAAPI si funciona; si no, software.
    #[default]
    Auto,
    /// Sólo software.
    Never,
    /// Sólo VAAPI: falla si no se puede (útil para el sondeo).
    Require,
}

/// Imagen decodificada ya en NV12 de 8 bits en memoria de sistema.
pub struct Nv12Picture {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub y_stride: usize,
    pub uv: Vec<u8>,
    pub uv_stride: usize,
    pub full_range: bool,
    pub bt709: bool,
    pub kind: DecoderKind,
    /// Copia del `pts` pasado a `decode` con la AU de la que sale.
    pub tag: i64,
    pub keyframe: bool,
    /// Profundidad de bits de origen (8 o 10).
    pub src_bits: u8,
}

/// Tiempos del último `decode`.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecodeTiming {
    /// send_packet + receive_frame.
    pub decode_us: u64,
    /// Descarga GPU -> RAM y conversión a NV12.
    pub download_us: u64,
    /// Parte de la descarga que es esperar/mapear la superficie VAAPI.
    pub map_us: u64,
}

struct FormatPolicy {
    hw: bool,
    require_hw: bool,
}

fn vaapi_fmt() -> c_int {
    ff::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int
}

unsafe extern "C" fn get_format(ctx: *mut ff::AVCodecContext, fmts: *const ff::AVPixelFormat) -> ff::AVPixelFormat {
    // SAFETY: opaque apunta al FormatPolicy encajado del Decoder, que vive más
    // que el contexto; fmts es una lista terminada en AV_PIX_FMT_NONE.
    unsafe {
        let pol = &*((*ctx).opaque as *const FormatPolicy);
        let list = fmts as *const c_int;
        let mut i = 0;
        let mut first_sw: Option<usize> = None;
        let mut vaapi: Option<usize> = None;
        while *list.add(i) != -1 {
            let f = *list.add(i);
            if f == vaapi_fmt() {
                vaapi = Some(i);
            } else if first_sw.is_none() {
                let desc = ff::av_pix_fmt_desc_get(*fmts.add(i));
                if !desc.is_null() && (*desc).flags & (ff::AV_PIX_FMT_FLAG_HWACCEL as u64) == 0 {
                    first_sw = Some(i);
                }
            }
            i += 1;
        }
        if pol.hw && !(*ctx).hw_device_ctx.is_null() {
            if let Some(v) = vaapi {
                return *fmts.add(v);
            }
        }
        if pol.require_hw {
            return ff::AVPixelFormat::AV_PIX_FMT_NONE;
        }
        match first_sw {
            Some(s) => *fmts.add(s),
            None => ff::AVPixelFormat::AV_PIX_FMT_NONE,
        }
    }
}

static INIT: Once = Once::new();

/// Silencia libav salvo errores (CAMDALF_AV_LOG=debug|verbose|warning para depurar).
pub fn init_ffmpeg_logging() {
    INIT.call_once(|| {
        let lvl = match std::env::var("CAMDALF_AV_LOG").as_deref() {
            Ok("debug") => ff::AV_LOG_DEBUG,
            Ok("verbose") => ff::AV_LOG_VERBOSE,
            Ok("warning") => ff::AV_LOG_WARNING,
            Ok("quiet") => ff::AV_LOG_QUIET,
            _ => ff::AV_LOG_ERROR,
        };
        // SAFETY: llamada global sin precondiciones.
        unsafe { ff::av_log_set_level(lvl as c_int) };
    });
}

pub(crate) fn av_err(code: c_int) -> String {
    let mut buf = [0 as std::os::raw::c_char; 128];
    // SAFETY: buf tiene el tamaño indicado; av_strerror siempre termina en NUL.
    unsafe {
        ff::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

pub struct Decoder {
    ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    mapped: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    hw_device: *mut ff::AVBufferRef,
    _policy: Box<FormatPolicy>,
    codec: Codec,
    decoder_name: String,
    hw_attempted: bool,
    scratch: Vec<u8>,
    pool: Vec<Vec<u8>>,
    use_transfer: bool,
    map_acc: std::time::Duration,
    pub timing: DecodeTiming,
}

// SAFETY: el contexto sólo se usa desde el hilo que posee el Decoder.
unsafe impl Send for Decoder {}

fn find_vaapi_config(codec: *const ff::AVCodec) -> bool {
    let mut i = 0;
    loop {
        // SAFETY: codec es válido; devuelve NULL al final de la lista.
        let cfg = unsafe { ff::avcodec_get_hw_config(codec, i) };
        if cfg.is_null() {
            return false;
        }
        // SAFETY: cfg no es NULL.
        let cfg = unsafe { &*cfg };
        if cfg.device_type == ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI
            && (cfg.methods & ff::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int) != 0
        {
            return true;
        }
        i += 1;
    }
}

/// Nodo DRM de render a usar (CAMDALF_VAAPI_DEVICE o el que elija libva).
fn vaapi_device_path() -> Option<std::ffi::CString> {
    std::env::var("CAMDALF_VAAPI_DEVICE").ok().and_then(|s| std::ffi::CString::new(s).ok())
}

impl Decoder {
    pub fn new(codec: Codec, policy: HwPolicy) -> Result<Self> {
        init_ffmpeg_logging();
        // SAFETY: búsquedas en el registro estático de libavcodec.
        let native = unsafe { ff::avcodec_find_decoder_by_name(codec.native_name().as_ptr()) };
        let any = unsafe { ff::avcodec_find_decoder(codec.id()) };

        let mut hw_device: *mut ff::AVBufferRef = ptr::null_mut();
        let mut chosen = ptr::null();
        let mut hw_attempted = false;
        if policy != HwPolicy::Never && !native.is_null() && find_vaapi_config(native) {
            let dev = vaapi_device_path();
            // SAFETY: hw_device recibe una referencia nueva o queda NULL.
            let r = unsafe {
                ff::av_hwdevice_ctx_create(
                    &mut hw_device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    dev.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
                    ptr::null_mut(),
                    0,
                )
            };
            if r >= 0 {
                chosen = native;
                hw_attempted = true;
            } else {
                hw_device = ptr::null_mut();
                tracing::info!("VAAPI no disponible: {}", av_err(r));
            }
        }
        if chosen.is_null() {
            if policy == HwPolicy::Require {
                if native.is_null() {
                    bail!("este FFmpeg no trae el decodificador nativo {} (necesario para VAAPI)", codec.name());
                }
                bail!("no se pudo abrir VAAPI para {}", codec.name());
            }
            chosen = if !native.is_null() { native } else { any };
        }
        if chosen.is_null() {
            bail!("este FFmpeg no tiene decodificador {}", codec.name());
        }

        // SAFETY: chosen es un AVCodec válido; el resto de punteros se comprueban.
        unsafe {
            let ctx = ff::avcodec_alloc_context3(chosen);
            if ctx.is_null() {
                ff::av_buffer_unref(&mut hw_device);
                bail!("avcodec_alloc_context3 falló");
            }
            let policy_box = Box::new(FormatPolicy {
                hw: hw_attempted,
                require_hw: policy == HwPolicy::Require,
            });
            (*ctx).opaque = &*policy_box as *const FormatPolicy as *mut _;
            (*ctx).get_format = Some(get_format);
            (*ctx).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            if hw_attempted {
                (*ctx).hw_device_ctx = ff::av_buffer_ref(hw_device);
                (*ctx).thread_count = 1;
                (*ctx).extra_hw_frames = 2;
            } else {
                let n = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
                (*ctx).thread_count = n as c_int;
                (*ctx).thread_type = ff::FF_THREAD_SLICE as c_int;
            }
            let r = ff::avcodec_open2(ctx, chosen, ptr::null_mut());
            let name = CStr::from_ptr((*chosen).name).to_string_lossy().into_owned();
            let mut me = Decoder {
                ctx,
                frame: ff::av_frame_alloc(),
                mapped: ff::av_frame_alloc(),
                pkt: ff::av_packet_alloc(),
                hw_device,
                _policy: policy_box,
                codec,
                decoder_name: name,
                hw_attempted,
                scratch: Vec::new(),
                pool: Vec::new(),
                map_acc: std::time::Duration::ZERO,
                use_transfer: std::env::var("CAMDALF_VAAPI_DOWNLOAD").as_deref() == Ok("transfer"),
                timing: DecodeTiming::default(),
            };
            if r < 0 {
                bail!("avcodec_open2({}): {}", me.decoder_name, av_err(r));
            }
            if me.frame.is_null() || me.mapped.is_null() || me.pkt.is_null() {
                bail!("sin memoria para AVFrame/AVPacket");
            }
            // Evita que un Drop parcial libere dos veces.
            me.hw_device = hw_device;
            Ok(me)
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// Nombre del decodificador libavcodec (h264, hevc, libopenh264...).
    pub fn decoder_name(&self) -> &str {
        &self.decoder_name
    }

    /// Se intentó VAAPI (el tipo real de cada imagen va en `Nv12Picture::kind`).
    pub fn hw_attempted(&self) -> bool {
        self.hw_attempted
    }

    /// Olvida las referencias (nueva sesión RTSP): la siguiente AU debe ser clave.
    pub fn flush(&mut self) {
        // SAFETY: ctx abierto y válido.
        unsafe { ff::avcodec_flush_buffers(self.ctx) };
    }

    /// Imágenes que el decodificador retiene por reordenación.
    pub fn reorder_delay(&self) -> i32 {
        // SAFETY: ctx válido mientras viva self.
        unsafe { (*self.ctx).has_b_frames }
    }

    /// Devuelve un búfer para reutilizar en próximas imágenes.
    pub fn recycle(&mut self, mut v: Vec<u8>) {
        if self.pool.len() < 8 {
            v.clear();
            self.pool.push(v);
        }
    }

    fn take_buf(&mut self, len: usize) -> Vec<u8> {
        let mut v = match self.pool.iter().position(|b| b.capacity() >= len) {
            Some(i) => self.pool.swap_remove(i),
            None => Vec::with_capacity(len),
        };
        // El contenido se sobrescribe entero; resize sólo rellena la primera vez.
        v.resize(len, 0);
        v
    }

    /// Envía una unidad de acceso completa (Annex-B) y entrega cada imagen
    /// decodificada a `out` en cuanto existe.
    pub fn decode(&mut self, au: &[u8], tag: i64, out: &mut dyn FnMut(Nv12Picture)) -> Result<()> {
        let t0 = std::time::Instant::now();
        let mut download = std::time::Duration::ZERO;
        self.map_acc = std::time::Duration::ZERO;
        // SAFETY: pkt/ctx/frame válidos; pkt apunta a `au` sin propiedad (buf NULL),
        // libavcodec copia los datos con relleno antes de volver de send_packet.
        unsafe {
            (*self.pkt).data = au.as_ptr() as *mut u8;
            (*self.pkt).size = au.len() as c_int;
            (*self.pkt).pts = tag;
            (*self.pkt).dts = ff::AV_NOPTS_VALUE;
            let mut r = ff::avcodec_send_packet(self.ctx, self.pkt);
            if r == ff::AVERROR(libc::EAGAIN) {
                // No debería pasar porque siempre vaciamos, pero por si acaso.
                download += self.drain(out)?;
                r = ff::avcodec_send_packet(self.ctx, self.pkt);
            }
            (*self.pkt).data = ptr::null_mut();
            (*self.pkt).size = 0;
            if r < 0 && r != ff::AVERROR_INVALIDDATA {
                bail!("avcodec_send_packet: {}", av_err(r));
            }
            download += self.drain(out)?;
            if r == ff::AVERROR_INVALIDDATA {
                bail!("datos no válidos para {}", self.decoder_name);
            }
        }
        let total = t0.elapsed();
        self.timing = DecodeTiming {
            decode_us: total.saturating_sub(download).as_micros() as u64,
            download_us: download.as_micros() as u64,
            map_us: self.map_acc.as_micros() as u64,
        };
        Ok(())
    }

    unsafe fn drain(&mut self, out: &mut dyn FnMut(Nv12Picture)) -> Result<std::time::Duration> {
        let mut dl = std::time::Duration::ZERO;
        loop {
            // SAFETY: ver decode().
            let r = unsafe { ff::avcodec_receive_frame(self.ctx, self.frame) };
            if r == ff::AVERROR(libc::EAGAIN) || r == ff::AVERROR_EOF {
                return Ok(dl);
            }
            if r < 0 {
                bail!("avcodec_receive_frame: {}", av_err(r));
            }
            let t = std::time::Instant::now();
            let pic = unsafe { self.download_nv12() };
            unsafe { ff::av_frame_unref(self.frame) };
            dl += t.elapsed();
            out(pic?);
        }
    }

    /// Convierte self.frame (VAAPI o software) a NV12 de 8 bits.
    unsafe fn download_nv12(&mut self) -> Result<Nv12Picture> {
        unsafe {
            let f = self.frame;
            let mut kind = DecoderKind::Software;
            let mut src = f;
            let mut uncached = false;
            if (*f).format == vaapi_fmt() {
                kind = DecoderKind::Vaapi;
                ff::av_frame_unref(self.mapped);
                (*self.mapped).format = ff::AVPixelFormat::AV_PIX_FMT_NONE as c_int;
                let tm = std::time::Instant::now();
                let mut r = if self.use_transfer {
                    -1
                } else {
                    ff::av_hwframe_map(self.mapped, f, 1 /* AV_HWFRAME_MAP_READ */)
                };
                if r >= 0 {
                    // La memoria mapeada de la GPU es write-combining: leerla con
                    // memcpy normal es lentísimo; av_image_copy_plane_uc_from usa
                    // cargas no temporales (SSE4.1).
                    uncached = true;
                } else {
                    ff::av_frame_unref(self.mapped);
                    r = ff::av_hwframe_transfer_data(self.mapped, f, 0);
                    if r < 0 {
                        bail!("descarga de VAAPI: {}", av_err(r));
                    }
                }
                src = self.mapped;
                self.map_acc += tm.elapsed();
            }
            let res = self.convert(src, uncached, kind);
            if src == self.mapped {
                ff::av_frame_unref(self.mapped);
            }
            res
        }
    }

    unsafe fn convert(&mut self, src: *const ff::AVFrame, uncached: bool, kind: DecoderKind) -> Result<Nv12Picture> {
        use ff::AVPixelFormat as P;
        unsafe {
            let s = &*src;
            let w = s.width as usize;
            let h = s.height as usize;
            if w == 0 || h == 0 {
                bail!("imagen sin tamaño");
            }
            let cw = w.div_ceil(2);
            let ch = h.div_ceil(2);
            let y_stride = w;
            let uv_stride = cw * 2;
            let mut y = self.take_buf(y_stride * h);
            let mut uv = self.take_buf(uv_stride * ch);
            let fmt = s.format;
            let plane = |i: usize, rows: usize| -> &[u8] {
                let ls = s.linesize[i] as usize;
                std::slice::from_raw_parts(s.data[i], ls * rows)
            };
            let full_range_fmt;
            let src_bits;
            if fmt == P::AV_PIX_FMT_NV12 as c_int {
                full_range_fmt = false;
                src_bits = 8;
                if uncached {
                    ff::av_image_copy_plane_uc_from(y.as_mut_ptr(), y_stride as isize, s.data[0], s.linesize[0] as isize, w as isize, h as c_int);
                    ff::av_image_copy_plane_uc_from(uv.as_mut_ptr(), uv_stride as isize, s.data[1], s.linesize[1] as isize, (cw * 2) as isize, ch as c_int);
                } else {
                    convert::copy_plane(&mut y, y_stride, plane(0, h), s.linesize[0] as usize, w, h);
                    convert::copy_plane(&mut uv, uv_stride, plane(1, ch), s.linesize[1] as usize, cw * 2, ch);
                }
            } else if fmt == P::AV_PIX_FMT_YUV420P as c_int || fmt == P::AV_PIX_FMT_YUVJ420P as c_int {
                full_range_fmt = fmt == P::AV_PIX_FMT_YUVJ420P as c_int;
                src_bits = 8;
                convert::copy_plane(&mut y, y_stride, plane(0, h), s.linesize[0] as usize, w, h);
                convert::interleave_uv(&mut uv, uv_stride, plane(1, ch), s.linesize[1] as usize, plane(2, ch), s.linesize[2] as usize, cw, ch);
            } else if fmt == P::AV_PIX_FMT_P010LE as c_int {
                full_range_fmt = false;
                src_bits = 10;
                let (yp, uvp) = if uncached {
                    // Primero a memoria cacheable, luego se reduce a 8 bits.
                    let ly = s.linesize[0] as usize;
                    let luv = s.linesize[1] as usize;
                    self.scratch.resize(ly * h + luv * ch, 0);
                    let (a, b) = self.scratch.split_at_mut(ly * h);
                    ff::av_image_copy_plane_uc_from(a.as_mut_ptr(), ly as isize, s.data[0], ly as isize, (w * 2) as isize, h as c_int);
                    ff::av_image_copy_plane_uc_from(b.as_mut_ptr(), luv as isize, s.data[1], luv as isize, (cw * 4) as isize, ch as c_int);
                    (&self.scratch[..ly * h], &self.scratch[ly * h..])
                } else {
                    (plane(0, h), plane(1, ch))
                };
                convert::narrow16(&mut y, y_stride, yp, s.linesize[0] as usize, w, h, 8);
                convert::narrow16(&mut uv, uv_stride, uvp, s.linesize[1] as usize, cw * 2, ch, 8);
            } else if fmt == P::AV_PIX_FMT_YUV420P10LE as c_int {
                full_range_fmt = false;
                src_bits = 10;
                convert::narrow16(&mut y, y_stride, plane(0, h), s.linesize[0] as usize, w, h, 2);
                convert::interleave_uv16(&mut uv, uv_stride, plane(1, ch), s.linesize[1] as usize, plane(2, ch), s.linesize[2] as usize, cw, ch, 2);
            } else {
                let name = ff::av_get_pix_fmt_name(std::mem::transmute::<c_int, ff::AVPixelFormat>(fmt));
                let n = if name.is_null() { "?".into() } else { CStr::from_ptr(name).to_string_lossy() };
                self.recycle(y);
                self.recycle(uv);
                return Err(anyhow!("formato de píxel no soportado: {n}"));
            }
            // Rango y matriz vienen del propio AVFrame original (el mapeado no los copia siempre).
            let orig = &*self.frame;
            let full_range = full_range_fmt || orig.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG;
            let bt709 = match orig.colorspace {
                ff::AVColorSpace::AVCOL_SPC_BT709 => true,
                ff::AVColorSpace::AVCOL_SPC_BT470BG | ff::AVColorSpace::AVCOL_SPC_SMPTE170M => false,
                // Sin especificar: HD y mayor se asume BT.709 (lo que hacen los reproductores).
                _ => h >= 720,
            };
            Ok(Nv12Picture {
                width: w as u32,
                height: h as u32,
                y,
                y_stride,
                uv,
                uv_stride,
                full_range,
                bt709,
                kind,
                tag: orig.pts,
                keyframe: orig.flags & ff::AV_FRAME_FLAG_KEY as c_int != 0,
                src_bits,
            })
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: cada free acepta NULL y pone el puntero a NULL.
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.frame);
            ff::av_frame_free(&mut self.mapped);
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_buffer_unref(&mut self.hw_device);
        }
    }
}

/// Resultado del sondeo de capacidades de decodificación de esta máquina.
#[derive(Clone, Debug, Default)]
pub struct DecodeCaps {
    pub h264_vaapi: bool,
    pub h264_software: bool,
    pub hevc_vaapi: bool,
    pub hevc_software: bool,
    /// Nombre del decodificador software de H.264 (h264 o libopenh264).
    pub h264_software_name: String,
    /// Versión de libavcodec cargada en tiempo de ejecución.
    pub libavcodec_version: String,
    /// Dentro del runtime Flatpak (existe /.flatpak-info).
    pub in_flatpak: bool,
    /// Detalle legible de cada prueba fallida.
    pub notes: Vec<String>,
}

impl DecodeCaps {
    pub fn best(&self, codec: Codec) -> Option<DecoderKind> {
        let (hw, sw) = match codec {
            Codec::H264 => (self.h264_vaapi, self.h264_software),
            Codec::H265 => (self.hevc_vaapi, self.hevc_software),
        };
        if hw {
            Some(DecoderKind::Vaapi)
        } else if sw {
            Some(DecoderKind::Software)
        } else {
            None
        }
    }

    /// Resumen de una línea en español para la barra de estado.
    pub fn summary(&self) -> String {
        let s = |hw: bool, sw: bool| match (hw, sw) {
            (true, _) => "VAAPI",
            (false, true) => "software",
            _ => "NO",
        };
        format!(
            "H.264: {} · H.265: {}{}",
            s(self.h264_vaapi, self.h264_software),
            s(self.hevc_vaapi, self.hevc_software),
            if self.in_flatpak { "" } else { " (fuera del runtime Flatpak)" }
        )
    }
}

const PROBE_H264: &[u8] = include_bytes!("probe/probe.h264");
const PROBE_HEVC: &[u8] = include_bytes!("probe/probe.hevc");

fn try_decode(codec: Codec, policy: HwPolicy) -> Result<(DecoderKind, String)> {
    let mut d = Decoder::new(codec, policy)?;
    let data = match codec {
        Codec::H264 => PROBE_H264,
        Codec::H265 => PROBE_HEVC,
    };
    let mut got = None;
    d.decode(data, 0, &mut |p| got = Some(p.kind)).context("decodificando el clip de prueba")?;
    if got.is_none() {
        // Un decodificador con retardo (p. ej. libopenh264) sólo suelta la imagen al vaciar.
        // SAFETY: ctx válido; send_packet(NULL) inicia el vaciado.
        unsafe {
            ff::avcodec_send_packet(d.ctx, ptr::null());
            d.drain(&mut |p| got = Some(p.kind))?;
        }
    }
    match got {
        Some(k) => Ok((k, d.decoder_name.clone())),
        None => bail!("{} no devolvió ninguna imagen", d.decoder_name),
    }
}

/// Prueba de verdad cada combinación decodificando un fotograma clave
/// incrustado de 320x240. Tarda unas decenas de ms; llamar una vez al arrancar.
pub fn probe_decoders() -> DecodeCaps {
    init_ffmpeg_logging();
    let mut caps = DecodeCaps {
        in_flatpak: std::path::Path::new("/.flatpak-info").exists(),
        ..Default::default()
    };
    // SAFETY: devuelve un entero empaquetado.
    let v = unsafe { ff::avcodec_version() };
    caps.libavcodec_version = format!("{}.{}.{}", v >> 16, (v >> 8) & 0xff, v & 0xff);
    for codec in [Codec::H264, Codec::H265] {
        let hw = match try_decode(codec, HwPolicy::Require) {
            Ok((DecoderKind::Vaapi, _)) => true,
            Ok(_) => false,
            Err(e) => {
                caps.notes.push(format!("{} VAAPI: {e:#}", codec.name()));
                false
            }
        };
        let sw = match try_decode(codec, HwPolicy::Never) {
            Ok((_, name)) => {
                if codec == Codec::H264 {
                    caps.h264_software_name = name;
                }
                true
            }
            Err(e) => {
                caps.notes.push(format!("{} software: {e:#}", codec.name()));
                false
            }
        };
        match codec {
            Codec::H264 => (caps.h264_vaapi, caps.h264_software) = (hw, sw),
            Codec::H265 => (caps.hevc_vaapi, caps.hevc_software) = (hw, sw),
        }
    }
    caps
}
