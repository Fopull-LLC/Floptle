//! The size a window's surface is configured at: every one of its physical
//! pixels.
//!
//! Natively that is what winit reports. In a browser winit sizes the window
//! from the canvas's `devicePixelContentBoxSize`, and that box is not always
//! the canvas's CSS size times `devicePixelRatio`: Chromium emulating a phone
//! reports it in CSS pixels while `devicePixelRatio` says 2.625, and a game
//! configured from it rendered a 915 × 412 picture that the browser stretched
//! over a 2402 × 1082 screen — every edge and every letter soft. Pointers
//! arrive as CSS position times the ratio either way ([`crate::touch`]).
//!
//! So a browser's surface is measured here, from the two figures that define
//! it — the canvas's CSS box and `devicePixelRatio` — and winit's box is used
//! where it agrees (it is snapped to the device's own pixel grid, which a
//! product of two rounded figures is not quite). It is measured again every
//! frame, so a rotation, a zoom, a page going full screen or a window moved
//! to another monitor is followed whether or not the browser announces it.
//!
//! Nothing here limits the surface for speed: the surface is the screen, so
//! the UI and its text are drawn at full resolution. What a frame costs is
//! held down where it is spent, by the scene's pixel limit
//! ([`floptle_scene::ProjectConfigDoc::max_scene_pixels`]).

/// How far, in device pixels on either axis, winit's box may sit from CSS
/// size times ratio and still be the same box: the two round differently.
const AGREE_PX: i64 = 2;

/// A browser's surface size, in device pixels, for a canvas `css` CSS pixels
/// big at `dpr` device pixels per CSS pixel, given the box winit `reported`.
///
/// winit's box where it agrees with `css × dpr`, else `css × dpr` itself;
/// winit's box when the canvas is not laid out yet (no CSS size, no ratio).
/// Each side is held to `max_side` (the GPU's largest texture) with the
/// aspect kept, and to at least 1.
// The browser build's alone; natively winit's size is the surface.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn web_surface_size(css: (f64, f64), dpr: f64, reported: (u32, u32), max_side: u32) -> (u32, u32) {
    let measured = (css.0 > 0.0 && css.1 > 0.0 && dpr.is_finite() && dpr > 0.0)
        .then(|| ((css.0 * dpr).round() as i64, (css.1 * dpr).round() as i64));
    let (w, h) = match measured {
        Some((w, h))
            if (w - reported.0 as i64).abs() <= AGREE_PX && (h - reported.1 as i64).abs() <= AGREE_PX =>
        {
            (reported.0 as f64, reported.1 as f64)
        }
        Some((w, h)) => (w as f64, h as f64),
        None => (reported.0 as f64, reported.1 as f64),
    };
    let max_side = max_side.max(1) as f64;
    let fit = (max_side / w.max(1.0)).min(max_side / h.max(1.0)).min(1.0);
    (((w * fit).floor() as u32).max(1), ((h * fit).floor() as u32).max(1))
}

/// The size `window`'s surface should be configured at now, in physical
/// pixels. Natively winit's; in a browser measured ([`web_surface_size`]).
/// `max_side` is the GPU's largest texture side.
pub(crate) fn window_surface_size(window: &winit::window::Window, max_side: u32) -> (u32, u32) {
    let size = window.inner_size();
    #[cfg(target_arch = "wasm32")]
    {
        use winit::platform::web::WindowExtWebSys;
        if let (Some(canvas), Some(page)) = (window.canvas(), web_sys::window()) {
            return web_surface_size(
                (canvas.client_width() as f64, canvas.client_height() as f64),
                page.device_pixel_ratio(),
                (size.width, size.height),
                max_side,
            );
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = max_side;
    (size.width, size.height)
}

impl crate::Editor {
    /// Configure the surface at the window's size now, if it is not already:
    /// whether a resize changed anything.
    pub(crate) fn fit_surface_to_window(&mut self) -> bool {
        let (Some(window), Some(gpu)) = (self.window.as_ref(), self.gpu.as_mut()) else { return false };
        let max_side = gpu.device.limits().max_texture_dimension_2d;
        let (w, h) = window_surface_size(window, max_side);
        if (w.max(1), h.max(1)) == (gpu.config.width, gpu.config.height) {
            return false;
        }
        gpu.resize(w, h);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_reported_in_css_pixels_is_measured_at_the_ratio() {
        // Chromium emulating a phone: the box is the CSS size, the ratio 2.625.
        assert_eq!(web_surface_size((915.0, 412.0), 2.625, (915, 412), 8192), (2402, 1082));
        assert_eq!(web_surface_size((915.0, 412.0), 3.0, (915, 412), 8192), (2745, 1236));
    }

    #[test]
    fn a_box_that_agrees_is_kept_as_the_browser_snapped_it() {
        // A real phone's device-pixel box, a pixel off the rounded product.
        assert_eq!(web_surface_size((915.0, 412.0), 2.625, (2401, 1081), 8192), (2401, 1081));
        // A desktop at 1x.
        assert_eq!(web_surface_size((1280.0, 720.0), 1.0, (1280, 720), 8192), (1280, 720));
    }

    #[test]
    fn a_canvas_not_laid_out_keeps_what_winit_says() {
        assert_eq!(web_surface_size((0.0, 0.0), 2.0, (640, 480), 8192), (640, 480));
        assert_eq!(web_surface_size((100.0, 100.0), 0.0, (640, 480), 8192), (640, 480));
        assert_eq!(web_surface_size((0.0, 0.0), 2.0, (0, 0), 8192), (1, 1), "never a 0-wide surface");
    }

    #[test]
    fn a_side_past_the_gpu_limit_is_held_with_the_aspect() {
        // 4K CSS at 2x on a GPU whose textures stop at 4096.
        let (w, h) = web_surface_size((3840.0, 2160.0), 2.0, (7680, 4320), 4096);
        assert_eq!(w, 4096);
        assert!((w as f64 / h as f64 - 16.0 / 9.0).abs() < 0.01, "{w}x{h}");
    }

    #[test]
    fn a_pointer_lands_where_it_is_on_the_measured_surface() {
        // The surface measured here and the pointer mapping in `touch` agree:
        // the bottom-right CSS pixel is the surface's bottom-right.
        let surface = web_surface_size((915.0, 412.0), 2.625, (915, 412), 8192);
        let (x, y) = crate::touch::to_surface((915.0 * 2.625, 412.0 * 2.625), (915.0, 412.0), 2.625, surface);
        assert!((x - surface.0 as f64).abs() < 1.0 && (y - surface.1 as f64).abs() < 1.0, "{x},{y}");
    }
}
