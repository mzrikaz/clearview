//! GPU enhancer: uploads a BGRA frame and renders the enhancement shader into any target view.

use crate::analysis::Params;
use crate::flicker::BANDS;

/// Uniforms of the denoise/deflicker pre-pass (matches `Dn` in denoise.wgsl).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct DnParams {
    rect: [f32; 4],
    texel: [f32; 2],
    strength: f32,
    reset: f32,
    gains: [f32; BANDS],
}

/// Per-frame inputs to the pre-pass.
pub struct Prepass<'a> {
    /// 0 = off, 1 = full temporal denoise.
    pub denoise: f32,
    /// Deflicker gains per horizontal band (all 1.0 = off).
    pub gains: &'a [f32],
    /// Scene cut: drop the history.
    pub cut: bool,
    pub rect: [f32; 4],
}

struct Textures {
    src: wgpu::Texture,
    /// Ping-pong history of denoised frames.
    hist: [wgpu::Texture; 2],
    /// Denoise bind group reading hist[i] as "previous".
    dn_bg: [wgpu::BindGroup; 2],
    /// Enhance bind group whose denoised input is hist[i].
    bg: [wgpu::BindGroup; 2],
    /// Index of the newest history texture.
    cur: usize,
    fresh: bool,
}

pub struct Enhancer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    dn_pipeline: wgpu::RenderPipeline,
    dn_layout: wgpu::BindGroupLayout,
    dn_uniforms: wgpu::Buffer,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    src: Option<Textures>,
}

const HIST_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

fn tex_entry(binding: u32, ty: wgpu::BindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::FRAGMENT, ty, count: None }
}

fn tex2d() -> wgpu::BindingType {
    wgpu::BindingType::Texture {
        multisampled: false,
        view_dimension: wgpu::TextureViewDimension::D2,
        sample_type: wgpu::TextureSampleType::Float { filterable: true },
    }
}

fn uniform() -> wgpu::BindingType {
    wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }
}

fn make_pipeline(
    device: &wgpu::Device,
    src: &'static str,
    layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("clearview"),
        source: wgpu::ShaderSource::Wgsl(src.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("clearview"),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("clearview"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

impl Enhancer {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let sampler_ty = wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering);
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("enhance"),
            entries: &[tex_entry(0, tex2d()), tex_entry(1, sampler_ty), tex_entry(2, uniform()), tex_entry(3, tex2d())],
        });
        let dn_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("denoise"),
            entries: &[tex_entry(0, tex2d()), tex_entry(1, tex2d()), tex_entry(2, sampler_ty), tex_entry(3, uniform())],
        });
        let pipeline = make_pipeline(device, include_str!("shader.wgsl"), &layout, target_format);
        let dn_pipeline = make_pipeline(device, include_str!("denoise.wgsl"), &dn_layout, HIST_FORMAT);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let buf = |label, size| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let uniforms = buf("params", std::mem::size_of::<Params>() as u64);
        let dn_uniforms = buf("denoise", std::mem::size_of::<DnParams>() as u64);
        Self { pipeline, layout, dn_pipeline, dn_layout, dn_uniforms, sampler, uniforms, src: None }
    }

    /// Upload a BGRA8 frame (rows of `stride` bytes) and run the denoise/deflicker pre-pass.
    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bgra: &[u8],
        w: u32,
        h: u32,
        stride: u32,
        pre: &Prepass,
    ) {
        let recreate = self.src.as_ref().is_none_or(|t| t.src.width() != w || t.src.height() != h);
        if recreate {
            self.src = Some(self.create_textures(device, w, h));
        }
        let t = self.src.as_mut().unwrap();
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &t.src,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bgra,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: Some(h) },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        let mut gains = [1f32; BANDS];
        if pre.gains.len() == BANDS {
            gains.copy_from_slice(pre.gains);
        }
        let dn = DnParams {
            rect: pre.rect,
            texel: [1.0 / w as f32, 1.0 / h as f32],
            strength: pre.denoise,
            reset: (pre.cut || t.fresh) as u32 as f32,
            gains,
        };
        t.fresh = false;
        queue.write_buffer(&self.dn_uniforms, 0, bytemuck::bytes_of(&dn));
        let next = 1 - t.cur;
        let view = t.hist[next].create_view(&Default::default());
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("denoise"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.dn_pipeline);
            pass.set_bind_group(0, &t.dn_bg[t.cur], &[]);
            pass.draw(0..6, 0..1);
        }
        queue.submit([enc.finish()]);
        t.cur = next;
    }

    fn create_textures(&self, device: &wgpu::Device, w: u32, h: u32) -> Textures {
        let make = |label, format, usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        // Non-sRGB on purpose: we grade in display (gamma-encoded) space.
        let src = make(
            "source",
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        let hist_usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT;
        let hist = [make("history0", HIST_FORMAT, hist_usage), make("history1", HIST_FORMAT, hist_usage)];
        let src_view = src.create_view(&Default::default());
        let hv = [hist[0].create_view(&Default::default()), hist[1].create_view(&Default::default())];
        let dn_bg = [0, 1].map(|i| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("denoise"),
                layout: &self.dn_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&src_view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&hv[i]) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    wgpu::BindGroupEntry { binding: 3, resource: self.dn_uniforms.as_entire_binding() },
                ],
            })
        });
        let bg = [0, 1].map(|i| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("enhance"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&src_view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    wgpu::BindGroupEntry { binding: 2, resource: self.uniforms.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&hv[i]) },
                ],
            })
        });
        Textures { src, hist, dn_bg, bg, cur: 0, fresh: true }
    }

    pub fn has_frame(&self) -> bool {
        self.src.is_some()
    }

    pub fn draw(&self, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView, params: &Params) {
        queue.write_buffer(&self.uniforms, 0, bytemuck::bytes_of(params));
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("enhance"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });
        if let Some(t) = &self.src {
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &t.bg[t.cur], &[]);
            pass.draw(0..6, 0..1);
        }
    }
}

/// Create a headless GPU device for preview and export: Metal on macOS, DirectX 12 on
/// Windows. If no hardware adapter is usable (old or driverless GPUs), fall back to the
/// system's software adapter (WARP on Windows) so the app still works, only slower.
pub fn headless_device() -> anyhow::Result<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let hardware = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }));
    let adapter = match hardware {
        Ok(a) => a,
        Err(e) => pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            force_fallback_adapter: true,
            ..Default::default()
        }))
        .map_err(|_| e)?,
    };
    Ok(pollster::block_on(adapter.request_device(&Default::default()))?)
}
