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
//! **Why a desktop window builds them behind it.** Built inside the pass
//! constructors, side by side, they held a desktop window shut too: a game
//! exported for Windows sat white, then black, and "Not responding" for
//! minutes on a two-core laptop before its title screen. On a software Vulkan
//! (lavapipe) the same boot measured 43 s to the first frame, nearly all of it
//! these eight; with them on worker threads ([`build_behind`]) the window
//! drew the title screen after 2 s, and went no more than about a second
//! without answering. Neither that title screen nor the game's first world drew with
//! any of them in its first 120 frames. A draw that does need one before its
//! worker is done waits for that build, as it would have waited at boot.
//!
//! A headless device (a probe, a test, a one-shot render) still builds them
//! up front. ([`crate::Gpu::pipeline_builds`] says which a device does.)

use std::sync::{Arc, OnceLock};

/// What builds the pipeline. Shareable across threads on a desktop, where
/// eager builds run side by side; a browser has no threads, and its wgpu
/// objects cannot cross one.
#[cfg(not(target_arch = "wasm32"))]
type Make = Arc<dyn Fn() -> wgpu::RenderPipeline + Send + Sync>;
#[cfg(target_arch = "wasm32")]
type Make = Arc<dyn Fn() -> wgpu::RenderPipeline>;

/// A render pipeline built on first use ([`LazyPipeline::get`]), or ahead of
/// it ([`LazyPipeline::build`], or [`build_behind`] on worker threads).
///
/// A clone is the same pipeline, not a second one: whichever of them builds
/// it first builds it for all, which is how a worker thread can build one
/// the pass that owns it is still holding.
#[derive(Clone)]
pub(crate) struct LazyPipeline {
    cell: Arc<OnceLock<wgpu::RenderPipeline>>,
    make: Make,
}

impl LazyPipeline {
    /// A pipeline `make` builds, not built yet.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn new(make: impl Fn() -> wgpu::RenderPipeline + Send + Sync + 'static) -> Self {
        LazyPipeline { cell: Arc::new(OnceLock::new()), make: Arc::new(make) }
    }

    /// A pipeline `make` builds, not built yet.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn new(make: impl Fn() -> wgpu::RenderPipeline + 'static) -> Self {
        LazyPipeline { cell: Arc::new(OnceLock::new()), make: Arc::new(make) }
    }

    /// The pipeline, built now if it has not been. A draw that asks for one a
    /// worker is building ([`build_behind`]) waits for that build rather than
    /// starting a second.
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

/// How the big pipelines of a pass being made get built — see
/// [`crate::Gpu::pipeline_builds`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipelineBuilds {
    /// All of them, now, side by side, before the pass is returned.
    UpFront,
    /// On worker threads, while the window goes on drawing: a desktop game's
    /// window. A draw that needs one before its worker is done waits for it.
    Behind,
    /// The first time something draws with each: a browser, whose GPU
    /// process has no threads to build them behind on.
    OnFirstDraw,
}

/// Build `pipelines` on worker threads, in order, and return at once.
/// A browser has no threads: there they wait for their first draw instead.
///
/// The workers are few — see [`behind_workers`] — and shared by every pass, so
/// a window opening on a two-core laptop keeps a core for itself.
pub(crate) fn build_behind(pipelines: Vec<LazyPipeline>) {
    #[cfg(not(target_arch = "wasm32"))]
    behind::queue(pipelines);
    #[cfg(target_arch = "wasm32")]
    drop(pipelines);
}

/// How many pipelines queued with [`build_behind`] are not built yet, and how
/// many have been built behind since the process started. A pipeline cache
/// is worth saving again once the first number reaches zero with the second
/// changed.
pub fn pipelines_behind() -> (usize, u64) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        behind::counts()
    }
    #[cfg(target_arch = "wasm32")]
    {
        (0, 0)
    }
}

/// How many threads build pipelines behind the window: half the machine's
/// threads, one or two. The driver keeps threads of its own busy inside each
/// build, and a two-core laptop drawing its window beside them must keep a
/// core for the game.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn behind_workers() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 2)
}

#[cfg(not(target_arch = "wasm32"))]
mod behind {
    use super::{LazyPipeline, behind_workers};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};

    struct Queue {
        waiting: VecDeque<LazyPipeline>,
        /// Workers alive now.
        workers: usize,
        /// Queued and not yet built: the waiting plus those on a worker.
        pending: usize,
    }

    static QUEUE: Mutex<Queue> = Mutex::new(Queue { waiting: VecDeque::new(), workers: 0, pending: 0 });
    static BUILT: AtomicU64 = AtomicU64::new(0);

    fn lock() -> MutexGuard<'static, Queue> {
        QUEUE.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn counts() -> (usize, u64) {
        (lock().pending, BUILT.load(Ordering::Acquire))
    }

    pub(super) fn queue(pipelines: Vec<LazyPipeline>) {
        let mut q = lock();
        let fresh: Vec<_> = pipelines.into_iter().filter(|p| !p.is_built()).collect();
        q.pending += fresh.len();
        q.waiting.extend(fresh);
        let most = behind_workers();
        while q.workers < most && q.workers < q.waiting.len() {
            let spawned = std::thread::Builder::new().name("floptle-pipelines-behind".into()).spawn(work);
            if spawned.is_err() {
                break;
            }
            q.workers += 1;
        }
        // No worker could be started: build them here rather than never.
        if q.workers == 0 {
            let all: Vec<_> = q.waiting.drain(..).collect();
            q.pending -= all.len();
            drop(q);
            for p in all {
                p.build();
            }
        }
    }

    /// One worker: build what is waiting until nothing is, then end.
    fn work() {
        loop {
            let next = {
                let mut q = lock();
                match q.waiting.pop_front() {
                    Some(p) => p,
                    None => {
                        q.workers -= 1;
                        return;
                    }
                }
            };
            // A build that panics (a driver failing) is the pipeline's first
            // draw's to report; this worker carries on with the rest.
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| next.build())).is_ok();
            lock().pending -= 1;
            if ok {
                BUILT.fetch_add(1, Ordering::AcqRel);
            }
        }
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

    /// Queued to be built behind, they are built without anything asking,
    /// once each; a draw that asks for one meanwhile gets that build rather
    /// than a second one beside it.
    #[test]
    fn built_behind_once_each_without_being_asked() {
        let gpu = Arc::new(crate::Gpu::headless(4, 4));
        let made = Arc::new(AtomicUsize::new(0));
        let lazies: Vec<LazyPipeline> = (0..3)
            .map(|_| {
                let (gpu, made) = (gpu.clone(), made.clone());
                LazyPipeline::new(move || {
                    made.fetch_add(1, Ordering::SeqCst);
                    pipeline(&gpu)
                })
            })
            .collect();
        let (_, built_before) = super::pipelines_behind();
        super::build_behind(lazies.clone());
        // A draw wanting the first one at once.
        let _ = lazies[0].get();
        let start = std::time::Instant::now();
        while !lazies.iter().all(LazyPipeline::is_built) {
            assert!(start.elapsed().as_secs() < 120, "pipelines queued behind were never built");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(made.load(Ordering::SeqCst), 3, "each pipeline built exactly once");
        // A clone is the same pipeline: asking through the owner builds nothing more.
        for l in &lazies {
            let _ = l.get();
        }
        assert_eq!(made.load(Ordering::SeqCst), 3);
        // The workers count what they built (at least the two nothing else asked for).
        let start = std::time::Instant::now();
        while super::pipelines_behind().1 < built_before + 2 {
            assert!(start.elapsed().as_secs() < 120, "the workers never counted their builds");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Queuing what is built already queues nothing.
        let (pending, _) = super::pipelines_behind();
        super::build_behind(lazies.clone());
        assert!(super::pipelines_behind().0 <= pending, "built pipelines were queued again");
    }

    #[test]
    fn half_the_threads_build_behind_one_or_two() {
        let n = super::behind_workers();
        assert!((1..=2).contains(&n), "{n} workers");
    }
}
