//! Vídeo NV12 directo a la GPU: dos texturas (Y en R8, UV en RG8) que se
//! suben tal cual desde el buzón y un shader WGSL que convierte a RGB y
//! escala. Ni conversión ni escalado en la CPU.

use camdalf_core::VideoFrame;
use camdalf_focus::PeakingMask;
use eframe::egui_wgpu::{self, wgpu, CallbackResources, CallbackTrait, ScreenDescriptor};
use std::sync::Arc;

const SHADER: &str = r#"
struct Params {
    uv_rect: vec4<f32>,
    flags: vec4<f32>,
    peak_color: vec4<f32>,
};

@group(0) @binding(0) var<uniform> p: Params;
@group(1) @binding(0) var tex_y: texture_2d<f32>;
@group(1) @binding(1) var tex_uv: texture_2d<f32>;
@group(1) @binding(2) var tex_peak: texture_2d<f32>;
@group(1) @binding(3) var samp: sampler;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    let c = vec2<f32>(f32(i & 1u), f32((i >> 1u) & 1u));
    var o: VOut;
    o.pos = vec4<f32>(c.x * 2.0 - 1.0, 1.0 - c.y * 2.0, 0.0, 1.0);
    o.uv = mix(p.uv_rect.xy, p.uv_rect.zw, c);
    return o;
}

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    var y = textureSample(tex_y, samp, in.uv).r;
    var c = textureSample(tex_uv, samp, in.uv).rg - vec2<f32>(128.0 / 255.0);
    if (p.flags.x < 0.5) {
        // Rango limitado (16..235 / 16..240).
        y = (y - 16.0 / 255.0) * (255.0 / 219.0);
        c = c * (255.0 / 224.0);
    }
    var rgb: vec3<f32>;
    if (p.flags.y > 0.5) {
        rgb = vec3<f32>(y + 1.5748 * c.y, y - 0.187324 * c.x - 0.468124 * c.y, y + 1.8556 * c.x);
    } else {
        rgb = vec3<f32>(y + 1.402 * c.y, y - 0.344136 * c.x - 0.714136 * c.y, y + 1.772 * c.x);
    }
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if (p.flags.z > 0.5) {
        let m = textureSample(tex_peak, samp, in.uv).r;
        rgb = mix(rgb, p.peak_color.rgb, clamp(m * 3.0, 0.0, 1.0) * p.peak_color.a);
    }
    if (p.flags.w > 0.5) {
        rgb = to_linear(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    uv_rect: [f32; 4],
    flags: [f32; 4],
    peak_color: [f32; 4],
}

/// Huecos de uniformes: 0 = vídeo principal, 1 = lupa.
pub const SLOTS: u64 = 2;

struct Planes {
    w: u32,
    h: u32,
    y: wgpu::Texture,
    uv: wgpu::Texture,
}

struct PeakTex {
    w: u32,
    h: u32,
    tex: wgpu::Texture,
}

pub struct VideoGpu {
    pipeline: wgpu::RenderPipeline,
    tex_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    uni_group: wgpu::BindGroup,
    uni_stride: u64,
    planes: Option<Planes>,
    peak: PeakTex,
    group: Option<wgpu::BindGroup>,
    last_seq: Option<u64>,
    last_peak_seq: Option<u64>,
    srgb_target: bool,
    warned: bool,
}

fn make_tex(device: &wgpu::Device, label: &str, w: u32, h: u32, format: wgpu::TextureFormat) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn upload(queue: &wgpu::Queue, tex: &wgpu::Texture, data: &[u8], stride: usize, w: u32, h: u32) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: Some(h) },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
}

/// Comprueba que los planos tienen los bytes que dicen sus strides.
pub fn frame_is_sane(f: &VideoFrame) -> bool {
    let (w, h) = (f.width as usize, f.height as usize);
    if w == 0 || h == 0 || f.y_stride < w {
        return false;
    }
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    f.uv_stride >= cw * 2 && f.y.len() >= f.y_stride * (h - 1) + w && f.uv.len() >= f.uv_stride * (ch - 1) + cw * 2
}

impl VideoGpu {
    /// Crea el pipeline y lo guarda en los recursos de callbacks de egui-wgpu.
    pub fn install(rs: &egui_wgpu::RenderState) {
        let gpu = VideoGpu::new(&rs.device, rs.target_format);
        rs.renderer.write().callback_resources.insert(gpu);
    }

    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> VideoGpu {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("camdalf-nv12"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let align = device.limits().min_uniform_buffer_offset_alignment as u64;
        let size = std::mem::size_of::<Params>() as u64;
        let uni_stride = size.div_ceil(align) * align;
        let uni_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("camdalf-nv12-uni"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(size),
                },
                count: None,
            }],
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let tex_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("camdalf-nv12-tex"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("camdalf-nv12"),
            bind_group_layouts: &[Some(&uni_layout), Some(&tex_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("camdalf-nv12"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("camdalf-nv12-uni"),
            size: uni_stride * SLOTS,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uni_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("camdalf-nv12-uni"),
            layout: &uni_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &uniforms,
                    offset: 0,
                    size: wgpu::BufferSize::new(size),
                }),
            }],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("camdalf-nv12"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let peak = PeakTex { w: 1, h: 1, tex: make_tex(device, "camdalf-peak", 1, 1, wgpu::TextureFormat::R8Unorm) };
        VideoGpu {
            pipeline,
            tex_layout,
            sampler,
            uniforms,
            uni_group,
            uni_stride,
            planes: None,
            peak,
            group: None,
            last_seq: None,
            last_peak_seq: None,
            srgb_target: format.is_srgb(),
            warned: false,
        }
    }

    fn rebuild_group(&mut self, device: &wgpu::Device) {
        let Some(pl) = &self.planes else { return };
        let vy = pl.y.create_view(&Default::default());
        let vuv = pl.uv.create_view(&Default::default());
        let vpk = self.peak.tex.create_view(&Default::default());
        self.group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("camdalf-nv12-tex"),
            layout: &self.tex_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&vy) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&vuv) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&vpk) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        }));
    }

    fn upload_frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, f: &VideoFrame) {
        if self.last_seq == Some(f.seq) && self.planes.as_ref().is_some_and(|p| p.w == f.width && p.h == f.height) {
            return;
        }
        if !frame_is_sane(f) {
            if !self.warned {
                tracing::warn!("fotograma {}x{} con planos incompletos; no se dibuja", f.width, f.height);
                self.warned = true;
            }
            return;
        }
        let (cw, ch) = (f.width.div_ceil(2), f.height.div_ceil(2));
        if !self.planes.as_ref().is_some_and(|p| p.w == f.width && p.h == f.height) {
            self.planes = Some(Planes {
                w: f.width,
                h: f.height,
                y: make_tex(device, "camdalf-y", f.width, f.height, wgpu::TextureFormat::R8Unorm),
                uv: make_tex(device, "camdalf-uv", cw, ch, wgpu::TextureFormat::Rg8Unorm),
            });
            self.rebuild_group(device);
        }
        if let Some(pl) = &self.planes {
            upload(queue, &pl.y, &f.y, f.y_stride, f.width, f.height);
            upload(queue, &pl.uv, &f.uv, f.uv_stride, cw, ch);
        }
        self.last_seq = Some(f.seq);
    }

    fn upload_peak(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, m: &PeakingMask) {
        if self.last_peak_seq == Some(m.seq) || m.width == 0 || m.height == 0 {
            return;
        }
        if m.data.len() < (m.width * m.height) as usize {
            return;
        }
        if self.peak.w != m.width || self.peak.h != m.height {
            self.peak = PeakTex {
                w: m.width,
                h: m.height,
                tex: make_tex(device, "camdalf-peak", m.width, m.height, wgpu::TextureFormat::R8Unorm),
            };
            self.rebuild_group(device);
        }
        upload(queue, &self.peak.tex, &m.data, m.width as usize, m.width, m.height);
        self.last_peak_seq = Some(m.seq);
    }
}

/// Un dibujo del vídeo (principal o lupa) dentro de un rectángulo de egui.
pub struct VideoPaint {
    pub frame: Option<Arc<VideoFrame>>,
    pub peaking: Option<Arc<PeakingMask>>,
    pub slot: u32,
    /// Región del fotograma a mostrar (u0, v0, u1, v1).
    pub uv_rect: [f32; 4],
}

impl CallbackTrait for VideoPaint {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        res: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(gpu) = res.get_mut::<VideoGpu>() else { return Vec::new() };
        let Some(f) = &self.frame else { return Vec::new() };
        gpu.upload_frame(device, queue, f);
        if let Some(m) = &self.peaking {
            gpu.upload_peak(device, queue, m);
        }
        let params = Params {
            uv_rect: self.uv_rect,
            flags: [
                f.full_range as u8 as f32,
                f.bt709 as u8 as f32,
                self.peaking.is_some() as u8 as f32,
                gpu.srgb_target as u8 as f32,
            ],
            peak_color: [1.0, 0.12, 0.12, 0.9],
        };
        let off = gpu.uni_stride * (self.slot as u64).min(SLOTS - 1);
        queue.write_buffer(&gpu.uniforms, off, bytemuck::bytes_of(&params));
        Vec::new()
    }

    fn paint(&self, _info: egui::PaintCallbackInfo, rp: &mut wgpu::RenderPass<'static>, res: &CallbackResources) {
        let Some(gpu) = res.get::<VideoGpu>() else { return };
        let Some(group) = &gpu.group else { return };
        if self.frame.is_none() || gpu.last_seq.is_none() {
            return;
        }
        let off = (gpu.uni_stride * (self.slot as u64).min(SLOTS - 1)) as u32;
        rp.set_pipeline(&gpu.pipeline);
        rp.set_bind_group(0, &gpu.uni_group, &[off]);
        rp.set_bind_group(1, group, &[]);
        rp.draw(0..4, 0..1);
    }
}

/// Rectángulo con la proporción del vídeo centrado en `avail`.
pub fn fit_rect(avail: egui::Rect, w: u32, h: u32) -> egui::Rect {
    if w == 0 || h == 0 || avail.width() <= 0.0 || avail.height() <= 0.0 {
        return avail;
    }
    let ar = w as f32 / h as f32;
    let (aw, ah) = (avail.width(), avail.height());
    let size = if aw / ah > ar { egui::vec2(ah * ar, ah) } else { egui::vec2(aw, aw / ar) };
    egui::Rect::from_center_size(avail.center(), size)
}

/// Región (u0,v0,u1,v1) de la lupa: `zoom` aumentos sobre `center`, con la
/// proporción del rectángulo de la lupa respecto al del vídeo.
pub fn magnifier_uv(center: (f32, f32), zoom: f32, mag: egui::Vec2, video: egui::Vec2) -> [f32; 4] {
    let w = (mag.x / (video.x * zoom.max(1.0))).min(1.0);
    let h = (mag.y / (video.y * zoom.max(1.0))).min(1.0);
    let u0 = (center.0 - w / 2.0).clamp(0.0, 1.0 - w);
    let v0 = (center.1 - h / 2.0).clamp(0.0, 1.0 - h);
    [u0, v0, u0 + w, v0 + h]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_letterbox() {
        let r = fit_rect(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 1000.0)), 1920, 1080);
        assert!((r.width() - 1000.0).abs() < 1e-3 && (r.height() - 562.5).abs() < 1e-3);
        assert!((r.center().y - 500.0).abs() < 1e-3);
    }

    #[test]
    fn magnifier_region_clamped() {
        let uv = magnifier_uv((0.99, 0.5), 4.0, egui::vec2(200.0, 112.5), egui::vec2(800.0, 450.0));
        assert!((uv[2] - 1.0).abs() < 1e-6);
        assert!(((uv[2] - uv[0]) - 0.0625).abs() < 1e-6);
    }

    #[test]
    fn sanity_checks_strides() {
        let t = std::time::Instant::now();
        let mut f = VideoFrame {
            width: 3,
            height: 3,
            y: vec![0; 4 * 3],
            y_stride: 4,
            uv: vec![0; 4 * 2],
            uv_stride: 4,
            full_range: false,
            bt709: true,
            seq: 0,
            t_recv: t,
            t_decoded: t,
        };
        assert!(frame_is_sane(&f));
        f.uv.truncate(5);
        assert!(!frame_is_sane(&f));
    }
}
