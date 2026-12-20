//! YUV frames to textures Slint can show. All use of Slint's unstable wgpu API
//! lives here.

use nvr_media::{Chroma, Frame};
use slint::wgpu_30::{WGPUConfiguration, WGPUSettings, wgpu};

const OUTPUT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

pub fn select_backend() -> Result<(), slint::PlatformError> {
    let mut settings = WGPUSettings::default();
    // Slint's default of 2048 is smaller than the main streams.
    settings.device_required_limits.max_texture_dimension_2d = 4096;
    // Do not wake a laptop's discrete GPU for this.
    settings.power_preference =
        wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower);
    slint::BackendSelector::new().require_wgpu_30(WGPUConfiguration::Automatic(settings)).select()
}

/// GPU objects shared by every video surface.
pub struct Converter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
}

impl Converter {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("video.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv to rgb"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(OUTPUT.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self { device: device.clone(), queue: queue.clone(), pipeline, sampler }
    }

    /// Runs `record` and submits everything it drew as one batch.
    pub fn batch(&self, record: impl FnOnce(&mut wgpu::CommandEncoder)) {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        record(&mut encoder);
        self.queue.submit([encoder.finish()]);
    }
}

/// What the textures were created for; any change recreates them.
#[derive(PartialEq, Eq, Clone, Copy)]
struct Shape {
    luma: (u32, u32),
    chroma: (u32, u32),
    layout: Chroma,
}

struct Target {
    shape: Shape,
    planes: Vec<wgpu::Texture>,
    params: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    output: wgpu::Texture,
}

/// The textures of one video tile.
#[derive(Default)]
pub struct Surface(Option<Target>);

impl Surface {
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Width and height of the last frame.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.0.as_ref().map(|t| t.shape.luma)
    }

    /// Uploads and converts a frame. Returns an image only when the texture was
    /// (re)created; otherwise the one already on screen was updated in place.
    ///
    /// The conversion is recorded into `encoder`; the caller submits it once for
    /// all surfaces.
    pub fn draw(
        &mut self,
        gpu: &Converter,
        encoder: &mut wgpu::CommandEncoder,
        frame: &Frame,
    ) -> Option<slint::Image> {
        let planes = frame.planes();
        let shape = Shape {
            luma: (planes[0].width, planes[0].height),
            chroma: (planes[1].width, planes[1].height),
            layout: frame.chroma(),
        };
        let max = gpu.device.limits().max_texture_dimension_2d;
        if shape.luma.0.max(shape.luma.1) > max {
            log::error!("{}x{} video exceeds the GPU limit of {max}", shape.luma.0, shape.luma.1);
            return None;
        }
        let recreated = self.0.as_ref().is_none_or(|t| t.shape != shape);
        if recreated {
            self.0 = Some(Target::new(gpu, shape));
        }
        let target = self.0.as_ref()?;

        for (texture, plane) in target.planes.iter().zip(&planes) {
            gpu.queue.write_texture(
                texture.as_image_copy(),
                plane.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(plane.stride),
                    rows_per_image: None,
                },
                texture.size(),
            );
        }
        gpu.queue.write_buffer(&target.params, 0, &params(frame));

        {
            let view = target.output.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(&gpu.pipeline);
            pass.set_bind_group(0, &target.bindings, &[]);
            pass.draw(0..3, 0..1);
        }
        if !recreated {
            return None;
        }
        slint::Image::try_from(target.output.clone())
            .inspect_err(|e| log::error!("importing texture: {e}"))
            .ok()
    }
}

impl Target {
    fn new(gpu: &Converter, shape: Shape) -> Self {
        let texture = |(width, height): (u32, u32), format, usage| {
            gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: usage | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
        };
        let upload = wgpu::TextureUsages::COPY_DST;
        let mut planes = vec![texture(shape.luma, wgpu::TextureFormat::R8Unorm, upload)];
        match shape.layout {
            Chroma::Interleaved => {
                planes.push(texture(shape.chroma, wgpu::TextureFormat::Rg8Unorm, upload));
            }
            Chroma::Planar => {
                for _ in 0..2 {
                    planes.push(texture(shape.chroma, wgpu::TextureFormat::R8Unorm, upload));
                }
            }
        }
        let params = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let views: Vec<_> = planes.iter().map(|t| t.create_view(&Default::default())).collect();
        let view = |binding: u32, i: usize| wgpu::BindGroupEntry {
            binding,
            // Interleaved chroma leaves the third slot unused.
            resource: wgpu::BindingResource::TextureView(&views[i.min(views.len() - 1)]),
        };
        let bindings = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &gpu.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: params.as_entire_binding() },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&gpu.sampler),
                },
                view(2, 0),
                view(3, 1),
                view(4, 2),
            ],
        });
        let output = texture(shape.luma, OUTPUT, wgpu::TextureUsages::RENDER_ATTACHMENT);
        Self { shape, planes, params, bindings, output }
    }
}

/// Uniforms matching `Params` in the shader.
fn params(frame: &Frame) -> [u8; 32] {
    let (kr, kb): (f32, f32) = if frame.bt709() { (0.2126, 0.0722) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let (offset, luma, chroma) = if frame.full_range() {
        (0.0, 1.0, 1.0)
    } else {
        (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0)
    };
    let interleaved = if frame.chroma() == Chroma::Interleaved { 1.0 } else { 0.0 };
    let values = [
        offset,
        luma,
        chroma,
        interleaved,
        2.0 * (1.0 - kr),
        2.0 * kb * (1.0 - kb) / kg,
        2.0 * kr * (1.0 - kr) / kg,
        2.0 * (1.0 - kb),
    ];
    let mut out = [0; 32];
    for (bytes, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(values) {
        *bytes = v.to_le_bytes();
    }
    out
}
