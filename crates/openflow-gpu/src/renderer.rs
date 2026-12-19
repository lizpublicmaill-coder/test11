use wgpu::*;
use anyhow::Result;

pub struct GpuRenderer {
    pub device: Device,
    pub queue: Queue,
    pub surface_format: TextureFormat,
}

impl GpuRenderer {
    pub async fn new() -> Result<Self> {
        let instance = Instance::new(InstanceDescriptor {
            backends: Backends::all(),
            ..Default::default()
        });
        let adapter = instance.request_adapter(&RequestAdapterOptions {
            power_preference: PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }).await.ok_or_else(|| anyhow::anyhow!("No GPU adapter"))?;

        let (device, queue) = adapter.request_device(&DeviceDescriptor {
            label: Some("openflow-device"),
            required_features: Features::empty(),
            required_limits: Limits::default(),
            memory_hints: MemoryHints::Performance,
        }, None).await?;

        Ok(Self { device, queue, surface_format: TextureFormat::Bgra8UnormSrgb })
    }

    pub fn create_texture(&self, width: u32, height: u32) -> Texture {
        self.device.create_texture(&TextureDescriptor {
            label: Some("frame-texture"),
            size: Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba8UnormSrgb,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST | TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        })
    }
}