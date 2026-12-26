//! A render pipeline that can wait to be built until something draws with it.
//!
//! **Why a browser needs this.** A browser builds every pipeline a page asks
//! for in its GPU process, on the one thread that also answers everything
//! else the page asks of the GPU, and a GPU process that thread holds for too
//! long is ended by the browser's watchdog: every page using the GPU loses its
//! device ("A valid external Instance reference no longer exists"). The
//! raster's lit surface shader and the raymarch are the two big ones: in a
//! headless Chrome (software GPU) one lit raster pipeline took 15 s to build,
//! and the six of them plus the raymarch's two were 100 of the 105 s the GPU
//! process spent on the 72 pipelines a game's boot asked for, all in one go,
//! before the first frame. A 2D game's title screen draws with none of them.
//!
//! On a desktop the same pipelines are built at once and side by side, as
//! before: there they cost seconds at most, spread over threads, and a game
//! that met its first lit surface mid-play would rather not stop for one.
//! ([`crate::Gpu::defers_pipelines`] says which a device does.)

use std::sync::OnceLock;

/// What builds the pipeline. Shareable across threads on a desktop, where
/// eager builds run side by side; a browser has no threads, and its wgpu
/// objects cannot cross one.
#[cfg(not(target_arch = "wasm32"))]
type Make = Box<dyn Fn() -> wgpu::RenderPipeline + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type Make = Box<dyn Fn() -> wgpu::RenderPipeline>;

/// A render pipeline built on first use ([`LazyPipeline::get`]), or ahead of
/// it ([`LazyPipeline::build`]).
pub(crate) struct LazyPipeline {
    cell: OnceLock<wgpu::RenderPipeline>,
    make: Make,
}

impl LazyPipeline {
    /// A pipeline `make` builds, not built yet.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn new(make: impl Fn() -> wgpu::RenderPipeline + Send + Sync + 'static) -> Self {
        LazyPipeline { cell: OnceLock::new(), make: Box::new(make) }
    }

    /// A pipeline `make` builds, not built yet.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn new(make: impl Fn() -> wgpu::RenderPipeline + 'static) -> Self {
        LazyPipeline { cell: OnceLock::new(), make: Box::new(make) }
    }

    /// The pipeline, built now if it has not been.
    pub(crate) fn get(&self) -> &wgpu::RenderPipeline {
        self.cell.get_or_init(|| (self.make)())
    }

    /// Build it now if it has not been: the eager path.
    pub(crate) fn build(&self) {
        let _ = self.get();
    }

    /// Whether it has been built.
    pub(crate) fn is_built(&self) -> bool {
        self.cell.get().is_some()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::LazyPipeline;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pipeline(gpu: &crate::Gpu) -> wgpu::RenderPipeline {
        let module = gpu.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lazy-test"),
            source: wgpu::ShaderSource::Wgsl(
                "@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
                 @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }"
                    .into(),
            ),
        });
        gpu.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lazy-test"),
            layout: None,
            vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            multiview_mask: None,
            cache: None,
        })
    }

    /// Nothing is built until it is asked for, and it is built once however
    /// often, and from however many threads, it is asked for.
    #[test]
    fn builds_once_on_first_use() {
        let gpu = Arc::new(crate::Gpu::headless(4, 4));
        let made = Arc::new(AtomicUsize::new(0));
        let lazy = {
            let (gpu, made) = (gpu.clone(), made.clone());
            LazyPipeline::new(move || {
                made.fetch_add(1, Ordering::SeqCst);
                pipeline(&gpu)
            })
        };
        assert!(!lazy.is_built());
        assert_eq!(made.load(Ordering::SeqCst), 0, "built before anything asked");
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let _ = lazy.get();
                });
            }
        });
        lazy.build();
        let _ = lazy.get();
        assert!(lazy.is_built());
        assert_eq!(made.load(Ordering::SeqCst), 1);
    }
}
