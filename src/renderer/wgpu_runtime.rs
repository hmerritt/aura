use super::precompiled::ShaderAssets;
use super::DesktopRect;
use crate::config::{ShaderColorSpace, ShaderConfig};
use crate::errors::Result;
use anyhow::{anyhow, bail, Context};
use bytemuck::{Pod, Zeroable};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Instant;
use winit::dpi::PhysicalSize;
use winit::window::Window;

const SHADER_POWER_PREFERENCE: wgpu::PowerPreference = wgpu::PowerPreference::LowPower;
const SHADER_MAX_FRAME_LATENCY: u8 = 1;
const SHADER_MEMORY_TARGET_MB: u64 = 80;
const COMPOSITE_SHADER_SOURCE: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(2.0, 0.0),
        vec2<f32>(0.0, 2.0),
    );

    var output: VertexOutput;
    output.position = vec4<f32>(positions[vertex_index], 0.0, 1.0);
    output.uv = uvs[vertex_index];
    return output;
}

@group(0) @binding(0) var source_texture: texture_2d<f32>;
@group(0) @binding(1) var source_sampler: sampler;

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(source_texture, source_sampler, input.uv);
}
"#;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct ShaderUniforms {
    time_seconds: f32,
    frame_index: f32,
    mouse_enabled: f32,
    direct_height: f32,
    resolution: [f32; 4],
    mouse: [f32; 4],
}

struct Composite {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl Composite {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let layout = create_composite_bind_group_layout(device);
        Self {
            pipeline: create_composite_pipeline(device, format, &layout),
            layout,
            sampler: create_composite_sampler(device),
        }
    }
}

struct InternalTarget {
    composite: Arc<Composite>,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
}

pub struct WgpuRuntime {
    _instance: Arc<wgpu::Instance>,
    adapter: Arc<wgpu::Adapter>,
    surface: wgpu::Surface<'static>,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    config: wgpu::SurfaceConfiguration,
    scene_pipeline: Arc<wgpu::RenderPipeline>,
    scene_bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    shader_name: &'static str,
    color_space: ShaderColorSpace,
    internal_target: Option<InternalTarget>,
    started_at: Instant,
    frame_index: u32,
    mouse_enabled: bool,
    resolution_percent: u8,
    surface_rect: DesktopRect,
    scene_rect: DesktopRect,
}

#[derive(Clone)]
pub(crate) struct SharedWgpuContext {
    instance: Arc<wgpu::Instance>,
    adapter: Arc<wgpu::Adapter>,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    scene_pipeline: Arc<wgpu::RenderPipeline>,
    scene_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    composite: Option<Arc<Composite>>,
    format: wgpu::TextureFormat,
}

impl WgpuRuntime {
    pub fn new(
        window: Arc<Window>,
        shader_assets: &ShaderAssets,
        shader_config: ShaderConfig,
        surface_rect: DesktopRect,
        scene_rect: DesktopRect,
    ) -> Result<Self> {
        Self::new_shared(
            window,
            shader_assets,
            shader_config,
            surface_rect,
            scene_rect,
            None,
        )
        .map(|(runtime, _)| runtime)
    }

    pub(crate) fn new_shared(
        window: Arc<Window>,
        shader_assets: &ShaderAssets,
        shader_config: ShaderConfig,
        surface_rect: DesktopRect,
        scene_rect: DesktopRect,
        shared: Option<SharedWgpuContext>,
    ) -> Result<(Self, SharedWgpuContext)> {
        let instance = shared.as_ref().map_or_else(
            || {
                Arc::new(wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_with_display_handle(Box::new(window.clone())),
                ))
            },
            |shared| shared.instance.clone(),
        );
        let surface = instance
            .create_surface(window.clone())
            .map_err(|error| anyhow!("failed to create wgpu surface: {error}"))?;

        let (adapter, device, queue) = if let Some(shared) = shared.as_ref() {
            (
                shared.adapter.clone(),
                shared.device.clone(),
                shared.queue.clone(),
            )
        } else {
            let adapter = Arc::new(
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: SHADER_POWER_PREFERENCE,
                    force_fallback_adapter: false,
                    compatible_surface: Some(&surface),
                    apply_limit_buckets: false,
                }))
                .context("failed to find a compatible GPU adapter")?,
            );
            let (device, queue) =
                pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("aura-shader-device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::default(),
                    ..Default::default()
                }))
                .context("failed to request GPU device")?;
            (adapter, Arc::new(device), Arc::new(queue))
        };

        let caps = surface.get_capabilities(&adapter);
        if caps.formats.is_empty() {
            bail!("adapter reported no surface formats");
        }
        let format = pick_surface_format(shader_config.color_space, &caps.formats);
        if shader_config.color_space == ShaderColorSpace::Unorm && format.has_srgb_suffix() {
            tracing::warn!(
                color_space = ?shader_config.color_space,
                surface_format = ?format,
                "non-srgb surface format was requested but unavailable; falling back to sRGB"
            );
        }
        tracing::info!(
            color_space = ?shader_config.color_space,
            surface_format = ?format,
            "shader runtime surface color format selected"
        );
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto);

        let output_size = PhysicalSize::new(
            surface_rect.width.max(1) as u32,
            surface_rect.height.max(1) as u32,
        );
        let internal_size = compute_internal_render_size(output_size, shader_config.resolution);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: output_size.width,
            height: output_size.height,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: u32::from(SHADER_MAX_FRAME_LATENCY),
        };

        let estimated_bytes =
            estimate_swapchain_memory_bytes(config.width, config.height, SHADER_MAX_FRAME_LATENCY);
        let estimated_mb = bytes_to_megabytes(estimated_bytes);
        tracing::info!(
            output_width = output_size.width,
            output_height = output_size.height,
            internal_width = internal_size.width,
            internal_height = internal_size.height,
            resolution_percent = shader_config.resolution,
            desktop_scope = ?shader_config.desktop_scope,
            power_preference = ?SHADER_POWER_PREFERENCE,
            max_frame_latency = SHADER_MAX_FRAME_LATENCY,
            memory_target_mb = SHADER_MEMORY_TARGET_MB,
            estimated_swapchain_mb = estimated_mb,
            "shader runtime surface memory estimate"
        );
        if estimated_mb > SHADER_MEMORY_TARGET_MB as f64 {
            tracing::warn!(
                memory_target_mb = SHADER_MEMORY_TARGET_MB,
                estimated_swapchain_mb = estimated_mb,
                "shader swapchain estimate exceeds memory target; continuing shader mode"
            );
        }

        surface.configure(&device, &config);

        let (scene_pipeline, scene_bind_group_layout) = if let Some(shared) = &shared {
            if shared.format != format {
                bail!("all macOS display surfaces must use the same color format");
            }
            (
                shared.scene_pipeline.clone(),
                shared.scene_bind_group_layout.clone(),
            )
        } else {
            let (pipeline, layout) = create_scene_pipeline(&device, format, shader_assets)?;
            (Arc::new(pipeline), Arc::new(layout))
        };
        let (uniform_buffer, scene_bind_group) =
            create_scene_binding(&device, &scene_bind_group_layout);
        let internal_target = create_internal_target(
            &device,
            output_size,
            internal_size,
            format,
            shared.and_then(|context| context.composite),
        );

        let shared = SharedWgpuContext {
            instance: instance.clone(),
            adapter: adapter.clone(),
            device: device.clone(),
            queue: queue.clone(),
            scene_pipeline: scene_pipeline.clone(),
            scene_bind_group_layout,
            composite: internal_target
                .as_ref()
                .map(|target| target.composite.clone()),
            format: config.format,
        };

        Ok((
            Self {
                _instance: instance,
                adapter,
                surface,
                device,
                queue,
                config,
                scene_pipeline,
                scene_bind_group,
                uniform_buffer,
                shader_name: shader_assets.name,
                color_space: shader_config.color_space,
                internal_target,
                started_at: Instant::now(),
                frame_index: 0,
                mouse_enabled: shader_config.mouse_enabled,
                resolution_percent: shader_config.resolution,
                surface_rect,
                scene_rect,
            },
            shared,
        ))
    }

    pub fn resize(&mut self, new_size: PhysicalSize<u32>) {
        if new_size.width == 0
            || new_size.height == 0
            || (self.config.width == new_size.width && self.config.height == new_size.height)
        {
            return;
        }

        self.config.width = new_size.width;
        self.config.height = new_size.height;
        self.surface_rect.width = new_size.width as i32;
        self.surface_rect.height = new_size.height as i32;
        self.scene_rect.width = new_size.width as i32;
        self.scene_rect.height = new_size.height as i32;
        self.surface.configure(&self.device, &self.config);
        self.recreate_internal_target();
    }

    pub fn apply_config(
        &mut self,
        shader_assets: &ShaderAssets,
        shader_config: ShaderConfig,
        surface_rect: DesktopRect,
        scene_rect: DesktopRect,
    ) -> Result<()> {
        let mut config = self.config.clone();
        config.width = surface_rect.width.max(1) as u32;
        config.height = surface_rect.height.max(1) as u32;
        if self.color_space != shader_config.color_space {
            let caps = self.surface.get_capabilities(&self.adapter);
            if caps.formats.is_empty() {
                bail!("adapter reported no surface formats");
            }
            config.format = pick_surface_format(shader_config.color_space, &caps.formats);
        }

        // Build a replacement before changing the live renderer. A shader load
        // failure must leave the previous settings and pipeline usable.
        let format_changed = config.format != self.config.format;
        if format_changed || self.shader_name != shader_assets.name {
            let (pipeline, layout) =
                create_scene_pipeline(&self.device, config.format, shader_assets)?;
            (self.uniform_buffer, self.scene_bind_group) =
                create_scene_binding(&self.device, &layout);
            self.scene_pipeline = Arc::new(pipeline);
            self.shader_name = shader_assets.name;
        }
        let surface_changed = format_changed
            || config.width != self.config.width
            || config.height != self.config.height;
        if surface_changed {
            self.surface.configure(&self.device, &config);
            self.config = config;
        }
        if format_changed {
            self.internal_target = None;
        }
        if surface_changed || self.resolution_percent != shader_config.resolution {
            self.resolution_percent = shader_config.resolution;
            self.recreate_internal_target();
        }
        self.color_space = shader_config.color_space;
        self.surface_rect = surface_rect;
        self.scene_rect = scene_rect;
        self.reset_animation(shader_config.mouse_enabled);
        Ok(())
    }

    pub(super) fn reset_animation(&mut self, mouse_enabled: bool) {
        self.mouse_enabled = mouse_enabled;
        self.started_at = Instant::now();
        self.frame_index = 0;
    }

    pub fn shutdown(self) {
        let started_at = Instant::now();
        tracing::info!("shader runtime shutdown started");
        poll_device_for_shutdown(&self.device);
        drop(self);
        tracing::info!(
            elapsed_ms = started_at.elapsed().as_millis(),
            "shader runtime shutdown finished"
        );
    }

    pub fn render(&mut self, mouse: [f32; 2]) -> Result<()> {
        let output = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(output)
            | wgpu::CurrentSurfaceTexture::Suboptimal(output) => output,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                bail!("GPU surface validation failed");
            }
        };

        let scale = f32::from(self.resolution_percent) / 100.0;
        let scaled_mouse = [mouse[0] * scale, mouse[1] * scale];
        let resolution = scene_resolution_uniform(self.surface_rect, self.scene_rect, scale);
        let uniforms = ShaderUniforms {
            time_seconds: self.started_at.elapsed().as_secs_f32(),
            frame_index: self.frame_index as f32,
            mouse_enabled: if self.mouse_enabled { 1.0 } else { 0.0 },
            direct_height: direct_height(self.internal_target.as_ref(), self.config.height),
            resolution,
            mouse: [scaled_mouse[0], scaled_mouse[1], 0.0, 0.0],
        };
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
        self.frame_index = self.frame_index.wrapping_add(1);

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("aura-shader-encoder"),
            });

        encode_frame(
            &mut encoder,
            &view,
            &self.scene_pipeline,
            &self.scene_bind_group,
            self.internal_target.as_ref(),
        );
        self.queue.submit([encoder.finish()]);
        self.queue.present(output);
        Ok(())
    }

    fn recreate_internal_target(&mut self) {
        let output_size = PhysicalSize::new(self.config.width, self.config.height);
        let internal_size = compute_internal_render_size(output_size, self.resolution_percent);
        if self.internal_target.as_ref().is_some_and(|target| {
            target.texture.width() == internal_size.width
                && target.texture.height() == internal_size.height
                && internal_size != output_size
        }) {
            return;
        }
        let composite = self.internal_target.take().map(|target| target.composite);
        self.internal_target = create_internal_target(
            &self.device,
            output_size,
            internal_size,
            self.config.format,
            composite,
        );
        tracing::info!(
            output_width = output_size.width,
            output_height = output_size.height,
            internal_width = internal_size.width,
            internal_height = internal_size.height,
            resolution_percent = self.resolution_percent,
            "shader runtime internal render target resized"
        );
    }
}

fn direct_height(internal: Option<&InternalTarget>, height: u32) -> f32 {
    if internal.is_none() {
        height as f32
    } else {
        0.0
    }
}

fn encode_frame(
    encoder: &mut wgpu::CommandEncoder,
    output: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    scene: &wgpu::BindGroup,
    internal: Option<&InternalTarget>,
) {
    let mut draw = |label,
                    view: &wgpu::TextureView,
                    pipeline: &wgpu::RenderPipeline,
                    binding: &wgpu::BindGroup| {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, binding, &[]);
        pass.draw(0..3, 0..1);
    };
    draw(
        "aura-shader-scene-pass",
        internal.map_or(output, |t| &t.view),
        pipeline,
        scene,
    );
    if let Some(target) = internal {
        draw(
            "aura-shader-composite-pass",
            output,
            &target.composite.pipeline,
            &target.bind_group,
        );
    }
}

fn create_scene_pipeline(
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
    shader_assets: &ShaderAssets,
) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout)> {
    let vertex_words = load_spirv_words(shader_assets.vertex_spirv)?;
    let vertex_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("aura-live-shader-vertex"),
        source: wgpu::ShaderSource::SpirV(Cow::Owned(vertex_words)),
    });
    let fragment_words = load_spirv_words(shader_assets.fragment_spirv)?;
    let fragment_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("aura-live-shader-fragment"),
        source: wgpu::ShaderSource::SpirV(Cow::Owned(fragment_words)),
    });

    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("aura-shader-bind-group-layout"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("aura-shader-pipeline-layout"),
        bind_group_layouts: &[Some(&bind_group_layout)],
        immediate_size: 0,
    });

    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("aura-shader-scene-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &vertex_shader,
            entry_point: Some("main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &fragment_shader,
            entry_point: Some("main"),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            polygon_mode: wgpu::PolygonMode::Fill,
            unclipped_depth: false,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });

    Ok((pipeline, bind_group_layout))
}

fn create_scene_binding(
    device: &wgpu::Device,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> (wgpu::Buffer, wgpu::BindGroup) {
    // render() writes the entire uniform block before the first draw.
    let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("aura-shader-uniforms"),
        size: std::mem::size_of::<ShaderUniforms>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("aura-shader-bind-group"),
        layout: bind_group_layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform_buffer.as_entire_binding(),
        }],
    });
    (uniform_buffer, bind_group)
}

fn create_composite_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("aura-composite-bind-group-layout"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    })
}

fn create_composite_sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("aura-composite-sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        ..Default::default()
    })
}

fn create_composite_pipeline(
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("aura-composite-shader"),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(COMPOSITE_SHADER_SOURCE)),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("aura-composite-pipeline-layout"),
        bind_group_layouts: &[Some(bind_group_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("aura-composite-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            polygon_mode: wgpu::PolygonMode::Fill,
            unclipped_depth: false,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn create_internal_target(
    device: &wgpu::Device,
    output: PhysicalSize<u32>,
    size: PhysicalSize<u32>,
    format: wgpu::TextureFormat,
    composite: Option<Arc<Composite>>,
) -> Option<InternalTarget> {
    if size == output {
        return None;
    }
    let composite = composite.unwrap_or_else(|| Arc::new(Composite::new(device, format)));
    Some(create_scaling_target(device, size, format, composite))
}

fn create_scaling_target(
    device: &wgpu::Device,
    size: PhysicalSize<u32>,
    format: wgpu::TextureFormat,
    composite: Arc<Composite>,
) -> InternalTarget {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("aura-shader-internal-target"),
        size: wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        texture_binding_view_dimension: None,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("aura-composite-bind-group"),
        layout: &composite.layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&composite.sampler),
            },
        ],
    });
    InternalTarget {
        composite,
        texture,
        view,
        bind_group,
    }
}

fn compute_internal_render_size(
    output_size: PhysicalSize<u32>,
    resolution_percent: u8,
) -> PhysicalSize<u32> {
    PhysicalSize::new(
        scale_dimension(output_size.width, resolution_percent),
        scale_dimension(output_size.height, resolution_percent),
    )
}

fn scale_dimension(dimension: u32, resolution_percent: u8) -> u32 {
    let scaled = (u64::from(dimension) * u64::from(resolution_percent)) / 100;
    scaled.max(1) as u32
}

fn scene_resolution_uniform(surface: DesktopRect, scene: DesktopRect, scale: f32) -> [f32; 4] {
    let scene_width = (scene.width.max(1) as f32 * scale).max(1.0);
    let scene_height = (scene.height.max(1) as f32 * scale).max(1.0);
    let origin_x = (surface.x - scene.x) as f32 * scale;
    // Winit display origins are top-left while fragment coordinates are bottom-left.
    let surface_top = surface.y - scene.y;
    let origin_y = (scene.height - surface_top - surface.height) as f32 * scale;
    [scene_width, scene_height, origin_x, origin_y]
}

fn pick_surface_format(
    color_space: ShaderColorSpace,
    formats: &[wgpu::TextureFormat],
) -> wgpu::TextureFormat {
    match color_space {
        ShaderColorSpace::Unorm => pick_unorm_surface_format(formats),
        ShaderColorSpace::Srgb => formats
            .iter()
            .copied()
            .find(|format| format.has_srgb_suffix())
            .unwrap_or(formats[0]),
    }
}

fn pick_unorm_surface_format(formats: &[wgpu::TextureFormat]) -> wgpu::TextureFormat {
    if let Some(format) = formats
        .iter()
        .copied()
        .find(|format| *format == wgpu::TextureFormat::Bgra8Unorm)
    {
        return format;
    }
    if let Some(format) = formats
        .iter()
        .copied()
        .find(|format| *format == wgpu::TextureFormat::Rgba8Unorm)
    {
        return format;
    }
    if let Some(format) = formats
        .iter()
        .copied()
        .find(|format| !format.has_srgb_suffix())
    {
        return format;
    }
    formats[0]
}

fn load_spirv_words(bytes: &[u8]) -> Result<Vec<u32>> {
    if !bytes.chunks_exact(4).remainder().is_empty() {
        bail!("embedded shader binary size is not a multiple of 4");
    }

    let mut words = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        words.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Ok(words)
}

fn estimate_swapchain_memory_bytes(width: u32, height: u32, max_frame_latency: u8) -> u64 {
    let bytes_per_frame = u64::from(width) * u64::from(height) * 4;
    bytes_per_frame * (u64::from(max_frame_latency) + 1)
}

fn bytes_to_megabytes(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn poll_device_for_shutdown(device: &wgpu::Device) {
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
}

// Compare the actual presentation passes, including the Y flip that the
// portable shader goldens (captured before compositing) cannot exercise.
#[cfg(test)]
pub(super) fn check_direct_output(
    gpu: &super::golden_tests::GoldenGpu,
    shader: &ShaderAssets,
    width: u32,
    height: u32,
) -> Result<()> {
    let size = PhysicalSize::new(width, height);
    for format in [
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Rgba8UnormSrgb,
    ] {
        let (pipeline, layout) = create_scene_pipeline(&gpu.device, format, shader)?;
        let (buffer, binding) = create_scene_binding(&gpu.device, &layout);
        let capture = |internal: Option<&InternalTarget>| {
            let uniforms = ShaderUniforms {
                time_seconds: 3.25,
                frame_index: 195.0,
                mouse_enabled: 1.0,
                direct_height: direct_height(internal, height),
                // One display within a larger virtual desktop.
                resolution: [width as f32 * 2.0, height as f32 * 2.0, 21.0, 43.0],
                mouse: [96.0, 40.0, 0.0, 0.0],
            };
            gpu.queue
                .write_buffer(&buffer, 0, bytemuck::bytes_of(&uniforms));
            gpu.capture(format, |encoder, view| {
                encode_frame(encoder, view, &pipeline, &binding, internal);
            })
        };
        let direct = create_internal_target(&gpu.device, size, size, format, None);
        assert!(direct.is_none());
        let reference = create_scaling_target(
            &gpu.device,
            size,
            format,
            Arc::new(Composite::new(&gpu.device, format)),
        );
        let expected = capture(Some(&reference))?;
        let actual = capture(direct.as_ref())?;
        // An sRGB decode/encode round trip may round by one code point.
        anyhow::ensure!(
            actual
                .iter()
                .zip(&expected)
                .all(|(a, b)| a.abs_diff(*b) <= 1),
            "{}: direct output differs from the composite pass in {format:?}",
            shader.name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a Windows GPU and windowing session"]
    #[allow(deprecated)] // The hidden test window does not run an application event loop.
    fn reloads_reuse_compatible_gpu_resources() -> Result<()> {
        use crate::config::ShaderDesktopScope;
        use winit::platform::windows::EventLoopBuilderExtWindows;
        let events = winit::event_loop::EventLoop::builder()
            .with_any_thread(true)
            .build()?;
        let size = PhysicalSize::new(640, 360);
        let window = Arc::new(
            events.create_window(
                Window::default_attributes()
                    .with_visible(false)
                    .with_inner_size(size),
            )?,
        );
        let rect = DesktopRect {
            x: 0,
            y: 0,
            width: 640,
            height: 360,
        };
        let shader = super::super::precompiled::shader_assets("gradient_glossy").unwrap();
        let mut config = ShaderConfig {
            name: shader.name.into(),
            target_fps: 60,
            resolution: 100,
            mouse_enabled: false,
            desktop_scope: ShaderDesktopScope::Virtual,
            color_space: ShaderColorSpace::Unorm,
        };
        let mut runtime = WgpuRuntime::new(window, shader, config.clone(), rect, rect)?;
        assert!(runtime.internal_target.is_none());
        let pipeline = runtime.scene_pipeline.clone();
        config.resolution = 50;
        runtime.apply_config(shader, config.clone(), rect, rect)?;
        let texture = runtime.internal_target.as_ref().unwrap().texture.clone();
        assert_eq!((texture.width(), texture.height()), (320, 180));
        for _ in 0..10 {
            config.mouse_enabled = !config.mouse_enabled;
            config.target_fps += 1;
            runtime.apply_config(shader, config.clone(), rect, rect)?;
            runtime.resize(size);
            assert!(Arc::ptr_eq(&pipeline, &runtime.scene_pipeline));
            assert_eq!(runtime.internal_target.as_ref().unwrap().texture, texture);
            runtime.render([42.0, 56.0])?;
        }
        let next = super::super::precompiled::shader_assets("silk").unwrap();
        config.name = next.name.into();
        runtime.apply_config(next, config.clone(), rect, rect)?;
        assert!(!Arc::ptr_eq(&pipeline, &runtime.scene_pipeline));
        assert_eq!(runtime.internal_target.as_ref().unwrap().texture, texture);
        runtime.render([0.0; 2])?;
        runtime.resize(PhysicalSize::new(800, 480));
        let resized = &runtime.internal_target.as_ref().unwrap().texture;
        assert_eq!((resized.width(), resized.height()), (400, 240));
        runtime.render([0.0; 2])?;

        let broken = ShaderAssets::new("broken", &[0], &[0]);
        assert!(runtime
            .apply_config(&broken, config.clone(), rect, rect)
            .is_err());
        assert_eq!(runtime.shader_name, next.name);
        assert_eq!(runtime.config.width, 800);
        runtime.render([0.0; 2])?;

        config.resolution = 100;
        config.color_space = ShaderColorSpace::Srgb;
        runtime.apply_config(next, config, rect, rect)?;
        assert!(runtime.internal_target.is_none());
        runtime.render([0.0; 2])?;
        runtime.shutdown();
        Ok(())
    }

    #[test]
    fn estimates_swapchain_memory_from_resolution_and_latency() {
        let bytes = estimate_swapchain_memory_bytes(3840, 2160, 1);
        assert_eq!(bytes, 66_355_200);
    }

    #[test]
    fn converts_bytes_to_megabytes() {
        let mb = bytes_to_megabytes(83_886_080);
        assert!((mb - 80.0).abs() < f64::EPSILON);
    }

    #[test]
    fn computes_internal_render_size_from_percentage() {
        let output = PhysicalSize::new(1920, 1080);
        let scaled = compute_internal_render_size(output, 50);
        assert_eq!(scaled, PhysicalSize::new(960, 540));
    }

    #[test]
    fn keeps_full_size_at_hundred_percent() {
        let output = PhysicalSize::new(1920, 1080);
        let scaled = compute_internal_render_size(output, 100);
        assert_eq!(scaled, output);
    }

    #[test]
    fn internal_render_size_clamps_to_at_least_one_pixel() {
        let output = PhysicalSize::new(10, 10);
        let scaled = compute_internal_render_size(output, 1);
        assert_eq!(scaled, PhysicalSize::new(1, 1));
    }

    #[test]
    fn viewport_uniform_converts_top_left_monitor_origins() {
        let scene = DesktopRect {
            x: -1920,
            y: -200,
            width: 4480,
            height: 1440,
        };
        let left = DesktopRect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let right = DesktopRect {
            x: 0,
            y: -200,
            width: 2560,
            height: 1440,
        };
        assert_eq!(
            scene_resolution_uniform(left, scene, 1.0),
            [4480.0, 1440.0, 0.0, 160.0]
        );
        assert_eq!(
            scene_resolution_uniform(right, scene, 0.5),
            [2240.0, 720.0, 960.0, 0.0]
        );
    }

    #[test]
    fn picks_unorm_format_when_requested() {
        let formats = [
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Bgra8Unorm,
        ];
        let chosen = pick_surface_format(ShaderColorSpace::Unorm, &formats);
        assert_eq!(chosen, wgpu::TextureFormat::Bgra8Unorm);
    }

    #[test]
    fn picks_srgb_format_when_requested() {
        let formats = [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ];
        let chosen = pick_surface_format(ShaderColorSpace::Srgb, &formats);
        assert_eq!(chosen, wgpu::TextureFormat::Rgba8UnormSrgb);
    }

    #[test]
    fn falls_back_when_unorm_is_unavailable() {
        let formats = [
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ];
        let chosen = pick_surface_format(ShaderColorSpace::Unorm, &formats);
        assert_eq!(chosen, wgpu::TextureFormat::Bgra8UnormSrgb);
    }
}
