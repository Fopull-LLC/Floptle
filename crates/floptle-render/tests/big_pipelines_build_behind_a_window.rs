//! **Behind a desktop window, the big pipelines build on worker threads, and
//! the passes are returned before they are done.** Built in the pass
//! constructors, they held an exported game's window white, then black, and
//! "Not responding" for minutes on a two-core laptop; on a software Vulkan
//! they were 90 of the 109 s that game took to reach its title screen, which
//! draws with none of them. (`Gpu::pipeline_builds`, `lazy_pipeline.rs`.)
//!
//! Here a headless device stands where a window does
//! (`set_pipeline_builds(Behind)`): the passes come back, every big pipeline is
//! built without anything drawing, and none is built twice — the workers
//! count each one once.

use floptle_render::{pipelines_behind, Gpu, PipelineBuilds, Raster, Raymarch};
use std::time::{Duration, Instant};

#[test]
fn big_pipelines_build_behind_the_window_without_a_draw() {
    let mut gpu = Gpu::headless(16, 16);
    if !gpu.adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
        eprintln!("skipped — this device cannot build the raster pass");
        return;
    }
    assert_eq!(gpu.pipeline_builds(), PipelineBuilds::UpFront, "a headless device builds up front unless told otherwise");
    gpu.set_pipeline_builds(PipelineBuilds::Behind);
    assert!(!gpu.defers_pipelines(), "behind is not on first draw");

    let (_, built_before) = pipelines_behind();
    let raster = Raster::new(&gpu);
    let march = Raymarch::new(&gpu);
    let (pending, _) = pipelines_behind();
    assert!(pending <= 8, "{pending} pipelines queued behind; the passes have eight big ones");

    // Nothing draws. They arrive anyway.
    let start = Instant::now();
    while raster.lit_pipelines_built() < 6 || march.march_pipelines_built() < 2 {
        assert!(
            start.elapsed() < Duration::from_secs(900),
            "after {:?}, {} of 6 lit and {} of 2 march pipelines built behind",
            start.elapsed(),
            raster.lit_pipelines_built(),
            march.march_pipelines_built()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The workers finish their count after the build itself lands.
    let start = Instant::now();
    loop {
        let (pending, built) = pipelines_behind();
        if pending == 0 {
            assert_eq!(built - built_before, 8, "the workers built {} pipelines for eight", built - built_before);
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "{pending} still pending after every pipeline was built");
        std::thread::sleep(Duration::from_millis(5));
    }
}
