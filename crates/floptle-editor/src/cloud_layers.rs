//! The scene's volumetric cloud layers ([`floptle_core::CloudLayer`]), as
//! the renderer's cloud passes take them (card 0589).
//!
//! Each frame every drawn layer is resolved against the scene: a sphere
//! layer finds its body (the node it names, or the CelestialBody it is on),
//! and takes that body's centre, turn, ground and air; a plane layer stands on
//! its own node. A sphere layer bound to a body replaces that body's flat
//! cloud deck ([`bound_bodies`]), so a planet never draws both.

use floptle_core::{CloudGeometry, CloudLayer, CloudUnits, Entity, World};
use floptle_core::math::{DQuat, DVec3};

/// The node a sphere layer on `e` wraps: the one its `body` names, else
/// `e` itself when it is a CelestialBody. `None` for a shell around its own
/// node, and for a plane.
pub(crate) fn layer_body(world: &World, e: Entity, layer: &CloudLayer) -> Option<Entity> {
    if layer.geometry != CloudGeometry::Sphere {
        return None;
    }
    if layer.body.is_empty() {
        return world.get::<floptle_core::CelestialBody>(e).map(|_| e);
    }
    world
        .query::<floptle_core::Name>()
        .find(|(b, n)| n.0 == layer.body && world.get::<floptle_core::CelestialBody>(*b).is_some())
        .map(|(b, _)| b)
}

/// The bodies a drawn sphere layer wraps: their flat decks give way to it.
pub(crate) fn bound_bodies(world: &World) -> Vec<Entity> {
    world
        .query::<CloudLayer>()
        .filter(|(e, _)| floptle_core::is_drawn(world, *e))
        .filter_map(|(e, l)| layer_body(world, e, l))
        .collect()
}

/// Where a layer on `e` is this frame.
pub(crate) fn place_of(world: &World, e: Entity, layer: &CloudLayer) -> floptle_render::CloudPlace {
    let own = floptle_core::world_transform(world, e);
    let mut place = floptle_render::CloudPlace {
        anchor: own.translation,
        rotation: DQuat::IDENTITY,
        ground: 0.0,
        bottom: layer.bottom,
        top: layer.top,
        atmo: None,
    };
    if layer.geometry == CloudGeometry::Plane {
        return place;
    }
    place.ground = layer.radius;
    let mut air_height = 0.0;
    if let Some(b) = layer_body(world, e, layer) {
        let t = floptle_core::world_transform(world, b);
        place.anchor = t.translation;
        place.rotation = t.rotation.as_dquat();
        if let Some(cb) = world.get::<floptle_core::CelestialBody>(b) {
            place.ground = cb.body_radius;
            air_height = cb.atmo_height;
            if cb.atmo_height > 0.0 && cb.atmo_density > 0.0 {
                place.atmo = Some(floptle_render::CloudAtmo {
                    height: cb.atmo_height,
                    density: cb.atmo_density.clamp(0.0, 1.0),
                    color: cb.atmo_color,
                });
            }
        }
    } else {
        place.rotation = own.rotation.as_dquat();
    }
    if layer.units == CloudUnits::Atmosphere {
        // Shares of the air; a body with none reads them as shares of a
        // tenth of its radius, so the layer still sits just over the ground.
        let h = if air_height > 0.0 { air_height } else { place.ground * 0.1 };
        place.bottom = layer.bottom * h;
        place.top = layer.top * h;
    }
    place
}

/// One layer ready to march, and the weather map it reads.
pub(crate) struct CloudDraw {
    pub layer: floptle_render::CloudLayerGpu,
    pub map: Option<String>,
    /// How far the camera is from the layer, for keeping the nearest when
    /// there are more than the renderer marches.
    pub reach: f64,
}

/// Every drawn layer as the renderer marches it for a camera at `cam`,
/// nearest first, at most [`floptle_render::MAX_CLOUD_LAYERS`]. `map_size`
/// answers a map's pixel size (the cube atlas's face size is read from it),
/// `None` where the map is not loaded yet.
pub(crate) fn gather(world: &World, cam: DVec3, mut map_size: impl FnMut(&str) -> Option<(u32, u32)>) -> Vec<CloudDraw> {
    let mut out: Vec<CloudDraw> = Vec::new();
    for (e, layer) in world.query::<CloudLayer>() {
        if !floptle_core::is_drawn(world, e) {
            continue;
        }
        let place = place_of(world, e, layer);
        let size = (!layer.map.is_empty()).then(|| map_size(&layer.map)).flatten();
        let reach = match layer.geometry {
            CloudGeometry::Sphere => ((cam - place.anchor).length() - place.ground - place.top).max(0.0),
            CloudGeometry::Plane => ((cam.y - place.anchor.y) - place.top).max(place.anchor.y + place.bottom - cam.y).max(0.0),
        };
        out.push(CloudDraw {
            layer: floptle_render::clouds::pack_layer(layer, &place, cam, size),
            map: size.map(|_| layer.map.clone()),
            reach,
        });
    }
    out.sort_by(|a, b| a.reach.total_cmp(&b.reach));
    out.truncate(floptle_render::MAX_CLOUD_LAYERS);
    out
}

/// This frame's layers, resolved before the renderer is borrowed: what
/// [`CloudFrame::march`] hands the cloud pass.
pub(crate) struct CloudFrame {
    draws: Vec<CloudDraw>,
    maps: Vec<Option<floptle_render::TexId>>,
}

impl CloudFrame {
    /// March this frame's layers for a view `size` pixels across with depth
    /// `depth`. Returns whether there is anything to composite.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn march(
        &self,
        gpu: &floptle_render::Gpu,
        raster: &mut floptle_render::Raster,
        raymarch: &floptle_render::Raymarch,
        clouds: &mut floptle_render::Clouds,
        depth: &wgpu::TextureView,
        size: (u32, u32),
    ) -> bool {
        let layers: Vec<_> = self.draws.iter().map(|d| d.layer).collect();
        let maps: Vec<Option<wgpu::TextureView>> =
            self.maps.iter().map(|m| m.and_then(|id| raster.texture_binding_data(gpu, id, true)).map(|(v, _)| v)).collect();
        clouds.march(gpu, raymarch, depth, size, &layers, &maps, floptle_render::CloudOptions::default())
    }
}

impl crate::Editor {
    /// Resolve this frame's cloud layers for a camera at `cam`, loading their
    /// maps, and make the cloud passes the first time there are any. `None`
    /// with no layer to draw.
    pub(crate) fn prepare_clouds(&mut self, cam: DVec3) -> Option<CloudFrame> {
        let names: Vec<String> = self
            .world
            .query::<CloudLayer>()
            .filter(|(e, _)| floptle_core::is_drawn(&self.world, *e))
            .map(|(_, l)| l.map.clone())
            .collect();
        if names.is_empty() {
            return None;
        }
        let mut ids: std::collections::HashMap<String, floptle_render::TexId> = std::collections::HashMap::new();
        for n in names.into_iter().filter(|n| !n.is_empty()) {
            if !ids.contains_key(&n)
                && let Some(id) = self.ensure_texture(&n)
            {
                ids.insert(n, id);
            }
        }
        if self.clouds.is_none()
            && let (Some(gpu), Some(raymarch)) = (self.gpu.as_ref(), self.raymarch.as_ref())
        {
            self.clouds = Some(floptle_render::Clouds::new(gpu, raymarch));
        }
        let raster = self.raster.as_ref()?;
        let draws = gather(&self.world, cam, |m| {
            ids.get(m).and_then(|id| raster.texture_size(*id)).map(|s| (s[0] as u32, s[1] as u32))
        });
        let maps = draws.iter().map(|d| d.map.as_ref().and_then(|m| ids.get(m).copied())).collect();
        Some(CloudFrame { draws, maps })
    }
}

/// Move every layer the engine drives on by `dt` seconds of play.
pub(crate) fn advance(world: &mut World, dt: f64) {
    let ids: Vec<Entity> = world.query::<CloudLayer>().map(|(e, _)| e).collect();
    for e in ids {
        if let Some(l) = world.get_mut::<CloudLayer>(e) {
            l.advance(dt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mean brightness of the middle of an RGBA8 picture `w` wide.
    #[cfg(feature = "editor-ui")]
    fn mid_mean(px: &[u8], w: u32, h: u32) -> f32 {
        let mut sum = 0.0;
        let mut n = 0.0;
        for y in h / 4..h * 3 / 4 {
            for x in w / 4..w * 3 / 4 {
                let i = ((y * w + x) * 4) as usize;
                sum += f32::from(px[i]) + f32::from(px[i + 1]) + f32::from(px[i + 2]);
                n += 3.0;
            }
        }
        sum / n
    }

    #[cfg(feature = "editor-ui")]
    fn shoot(ed: &mut crate::Editor, at: DVec3, pitch: f64) -> Vec<u8> {
        use floptle_render::{Projection, RenderCamera};
        let rot = floptle_core::math::Quat::from_rotation_x(pitch as f32);
        let cam = RenderCamera::new(at, rot, Projection::of_camera(1.1, false, 1.0, 0.05, 300_000.0));
        crate::shot::render_frame_pixels(ed, &cam, None, 64, 36, u32::MAX, false).expect("a device")
    }

    /// **A layer is drawn, and a planet's flat deck gives way only to a layer
    /// bound to it (0589).** Under a dark sky a cloud layer overhead lights
    /// the picture up; a planet wearing a deck changes when a sphere layer
    /// takes it over, even an empty one; and with the layer gone the planet
    /// draws exactly as it did before, so a body without one keeps its look.
    #[cfg(feature = "editor-ui")]
    #[test]
    fn a_layer_is_drawn_and_only_a_bound_body_loses_its_deck() {
        use floptle_core::Matter;
        let Some(mut ed) = crate::offscreen::test_editor_with_gpu() else { return };
        ed.project.retro = false;
        let sky = ed.world.spawn();
        ed.world.insert(sky, Matter::Skybox { color: [0.05, 0.07, 0.15], size: 250_000.0, texture: None, tint: [1.0; 3], shader: None, shader_params: Default::default() });
        let up = 1.1;
        let clear = mid_mean(&shoot(&mut ed, DVec3::new(0.0, 2.0, 0.0), up), 64, 36);
        let deck = ed.world.spawn();
        ed.world.insert(deck, floptle_core::Transform::default());
        ed.world.insert(deck, CloudLayer { coverage: 0.9, ..CloudLayer::default() });
        let cloudy = mid_mean(&shoot(&mut ed, DVec3::new(0.0, 2.0, 0.0), up), 64, 36);
        assert!(cloudy > clear + 15.0, "a layer overhead drew nothing: {clear} clear, {cloudy} under cloud");
        ed.world.despawn(deck);

        let r = 900.0;
        let planet = ed.world.spawn();
        ed.world.insert(planet, floptle_core::Name("Planet".into()));
        ed.world.insert(planet, floptle_core::Transform { scale: floptle_core::math::Vec3::splat((r / 0.85) as f32), ..Default::default() });
        ed.world.insert(planet, Matter::Primitive { shape: floptle_core::Shape::Sphere, color: [0.1, 0.2, 0.1] });
        ed.world.insert(planet, floptle_core::CelestialBody { body_radius: r, atmo_height: 300.0, atmo_color: [0.35, 0.55, 1.0], clouds: 0.9, ..Default::default() });
        let orbit = DVec3::new(0.0, 0.0, 3.0 * r);
        let before = shoot(&mut ed, orbit, 0.0);
        ed.world.insert(planet, CloudLayer { coverage: 0.0, ..CloudLayer::sphere() });
        let bound = shoot(&mut ed, orbit, 0.0);
        ed.world.remove::<CloudLayer>(planet);
        let after = shoot(&mut ed, orbit, 0.0);
        let diff = |a: &[u8], b: &[u8]| a.iter().zip(b).map(|(x, y)| f32::from(x.abs_diff(*y))).sum::<f32>() / a.len() as f32;
        assert!(diff(&before, &bound) > 2.0, "the deck stayed under a layer bound to its planet ({})", diff(&before, &bound));
        assert!(diff(&before, &after) < 0.5, "a planet without a layer drew differently ({})", diff(&before, &after));
    }

    /// A sphere layer on a planet binds to it and replaces its deck; one
    /// naming another body binds to that body; a plane binds to nothing.
    #[test]
    fn a_sphere_layer_binds_to_its_body() {
        let mut w = World::default();
        let planet = w.spawn();
        w.insert(planet, floptle_core::Name("Planet".into()));
        w.insert(planet, floptle_core::CelestialBody { body_radius: 900.0, atmo_height: 300.0, ..Default::default() });
        w.insert(planet, floptle_core::Transform::default());
        w.insert(planet, CloudLayer::sphere());
        let other = w.spawn();
        w.insert(other, floptle_core::Transform::default());
        w.insert(other, CloudLayer { body: "Planet".into(), ..CloudLayer::sphere() });
        let flat = w.spawn();
        w.insert(flat, floptle_core::Transform::default());
        w.insert(flat, CloudLayer::default());
        // A plane layer that names the planet is still a plane: no deck goes.
        let named_plane = w.spawn();
        w.insert(named_plane, floptle_core::Transform::default());
        w.insert(named_plane, CloudLayer { body: "Planet".into(), ..CloudLayer::default() });
        assert_eq!(bound_bodies(&w), vec![planet, planet]);
        let p = place_of(&w, other, w.get::<CloudLayer>(other).unwrap());
        assert_eq!(p.ground, 900.0);
        assert!((p.bottom - 0.2 * 300.0).abs() < 1e-9 && (p.top - 0.45 * 300.0).abs() < 1e-9, "{p:?}");
        w.insert(planet, floptle_core::Disabled);
        assert!(bound_bodies(&w).iter().all(|b| *b == planet) && bound_bodies(&w).len() == 1, "a switched-off layer still took the deck");
    }
}
