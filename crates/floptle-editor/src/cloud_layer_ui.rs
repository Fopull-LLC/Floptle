//! The Inspector's Cloud Layer section ([`floptle_core::CloudLayer`], card 0589).

use floptle_core::{CloudGeometry, CloudLayer, CloudUnits};

fn drag32(ui: &mut egui::Ui, label: &str, v: &mut f32, speed: f64, hover: &str) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ui.add(egui::DragValue::new(v).speed(speed)).on_hover_text(hover).changed()
    })
    .inner
}

fn drag64(ui: &mut egui::Ui, label: &str, v: &mut f64, speed: f64, hover: &str) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ui.add(egui::DragValue::new(v).speed(speed)).on_hover_text(hover).changed()
    })
    .inner
}

fn slide(ui: &mut egui::Ui, label: &str, v: &mut f32, range: std::ops::RangeInclusive<f32>, hover: &str) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        crate::responsive::slider(ui, egui::Slider::new(v, range), "").on_hover_text(hover).changed()
    })
    .inner
}

fn pair32(ui: &mut egui::Ui, label: &str, v: &mut [f32; 2], hover: &str) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.label(label).on_hover_text(hover);
        let a = ui.add(egui::DragValue::new(&mut v[0]).speed(0.01)).changed();
        let b = ui.add(egui::DragValue::new(&mut v[1]).speed(0.01)).changed();
        a || b
    })
    .inner
}

fn colour(ui: &mut egui::Ui, label: &str, v: &mut [f32; 3], hover: &str) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        crate::eyedropper::rgb(ui, v).on_hover_text(hover).changed()
    })
    .inner
}

/// Draw the section for `layer`; returns whether anything changed.
pub(crate) fn cloud_layer_ui(ui: &mut egui::Ui, layer: &mut CloudLayer) -> bool {
    let mut ch = false;
    ui.horizontal_wrapped(|ui| {
        ui.label("Shape");
        for g in [CloudGeometry::Sphere, CloudGeometry::Plane] {
            let hover = match g {
                CloudGeometry::Sphere => "a shell around a body, between two altitudes",
                CloudGeometry::Plane => "a slab over a flat world, between two heights",
            };
            if ui.selectable_label(layer.geometry == g, g.name()).on_hover_text(hover).clicked() && layer.geometry != g {
                layer.geometry = g;
                ch = true;
            }
        }
    });
    match layer.geometry {
        CloudGeometry::Sphere => {
            ui.horizontal_wrapped(|ui| {
                ui.label("Body");
                ch |= ui
                    .text_edit_singleline(&mut layer.body)
                    .on_hover_text("the CelestialBody node the shell wraps, by name; empty = this node when it is one")
                    .changed();
            });
            ch |= drag64(ui, "Radius", &mut layer.radius, 1.0, "the shell's ground radius, with no body");
            ui.horizontal_wrapped(|ui| {
                ui.label("Altitudes in");
                for u in [CloudUnits::Metres, CloudUnits::Atmosphere] {
                    if ui.selectable_label(layer.units == u, u.name()).clicked() && layer.units != u {
                        layer.units = u;
                        ch = true;
                    }
                }
            });
            let (speed, hover) = match layer.units {
                CloudUnits::Metres => (1.0, "metres over the ground"),
                CloudUnits::Atmosphere => (0.01, "shares of the body's atmosphere height"),
            };
            ch |= drag64(ui, "Base", &mut layer.bottom, speed, hover);
            ch |= drag64(ui, "Top", &mut layer.top, speed, hover);
        }
        CloudGeometry::Plane => {
            ch |= drag64(ui, "Base", &mut layer.bottom, 1.0, "metres over this node");
            ch |= drag64(ui, "Top", &mut layer.top, 1.0, "metres over this node");
            ui.horizontal_wrapped(|ui| {
                ui.label("Extent").on_hover_text("the slab's size around this node, x and z; 0 = endless");
                ch |= ui.add(egui::DragValue::new(&mut layer.size[0]).speed(10.0)).changed();
                ch |= ui.add(egui::DragValue::new(&mut layer.size[1]).speed(10.0)).changed();
            });
            ch |= drag64(ui, "Edge fade", &mut layer.edge_fade, 1.0, "how far in from a bounded slab's edge the clouds fade in");
        }
    }
    egui::CollapsingHeader::new("Weather").id_salt("cloud_weather").default_open(true).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Map");
            ch |= ui
                .text_edit_singleline(&mut layer.map)
                .on_hover_text(
                    "a weather texture (a path, or gpu:N from a compute shader); empty = the layer's own. \
                     R coverage, G type, B density, A free. A sphere reads a cube3x2 atlas, a plane an XZ image.",
                )
                .changed();
        });
        if layer.map.is_empty() {
            ch |= slide(ui, "Coverage", &mut layer.coverage, 0.0..=1.0, "how much of the sky is cloud");
            ch |= slide(ui, "Type", &mut layer.type_bias, 0.0..=1.0, "0 stratus, 0.5 cumulus, 1 cumulonimbus");
            ch |= drag32(ui, "System size", &mut layer.weather_scale, 10.0, "metres across a weather system; 0 = auto");
        } else {
            if layer.geometry == CloudGeometry::Plane {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Map origin").on_hover_text("where the map's corner lies in world XZ");
                    ch |= ui.add(egui::DragValue::new(&mut layer.map_origin[0]).speed(10.0)).changed();
                    ch |= ui.add(egui::DragValue::new(&mut layer.map_origin[1]).speed(10.0)).changed();
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Map size").on_hover_text("metres the map spans, x and z");
                    ch |= ui.add(egui::DragValue::new(&mut layer.map_size[0]).speed(10.0)).changed();
                    ch |= ui.add(egui::DragValue::new(&mut layer.map_size[1]).speed(10.0)).changed();
                });
                ch |= ui.checkbox(&mut layer.map_tile, "Repeat the map").changed();
            }
            ui.horizontal_wrapped(|ui| {
                ui.label("Coverage from");
                for c in 0..4u8 {
                    if ui.selectable_label(layer.coverage_channel == c, CloudLayer::channel_name(c)).clicked() {
                        layer.coverage_channel = c;
                        ch = true;
                    }
                }
            });
            ch |= pair32(ui, "Coverage remap", &mut layer.coverage_remap, "the channel value that reads as no cloud, and as full cover");
            ch |= pair32(ui, "Type remap", &mut layer.type_remap, "G's value that reads as stratus, and as cumulonimbus");
            ch |= pair32(ui, "Density remap", &mut layer.density_remap, "B's value that reads as dry, and as wettest");
        }
    });
    egui::CollapsingHeader::new("Motion").id_salt("cloud_motion").show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("Wind").on_hover_text("m/s in the layer's frame (the body's, for a sphere)");
            for v in layer.wind.iter_mut() {
                ch |= ui.add(egui::DragValue::new(v).speed(0.1)).changed();
            }
        });
        ch |= drag32(ui, "Evolution", &mut layer.evolution, 0.01, "how fast the shapes boil and change");
        ch |= ui
            .checkbox(&mut layer.auto_advance, "Engine drives the wind")
            .on_hover_text("off: a script sets offset and phase itself (save/load, time warp); the same values draw the same clouds")
            .changed();
        ui.horizontal_wrapped(|ui| {
            ui.label("Offset").on_hover_text("how far the wind has carried the shapes, metres");
            for v in layer.offset.iter_mut() {
                ch |= ui.add(egui::DragValue::new(v).speed(1.0)).changed();
            }
        });
        ch |= drag64(ui, "Phase", &mut layer.phase, 0.01, "the boil clock");
    });
    egui::CollapsingHeader::new("Shape").id_salt("cloud_shape").show(ui, |ui| {
        ch |= drag32(ui, "Shape scale", &mut layer.shape_scale, 10.0, "metres across a cloud's base shape; 0 = from the layer's thickness");
        ui.horizontal_wrapped(|ui| {
            ui.label("Octaves");
            ch |= ui.add(egui::Slider::new(&mut layer.shape_octaves, 1..=4)).on_hover_text("how many noise octaves wear the base shape down").changed();
        });
        ch |= drag32(ui, "Detail scale", &mut layer.detail_scale, 1.0, "metres across the edge detail; 0 = a sixth of the shape");
        ch |= slide(ui, "Detail", &mut layer.detail_strength, 0.0..=1.0, "how much the detail frays the edges");
        ch |= slide(ui, "Curl", &mut layer.curl, 0.0..=1.0, "a swirl through the detail");
        ch |= drag32(ui, "Density", &mut layer.density, 0.01, "how thick the cloud is");
        ch |= slide(ui, "Edge sharpness", &mut layer.edge_sharpness, 0.0..=1.0, "0 soft and wispy, 1 hard toon edges");
        ch |= slide(ui, "Flat base", &mut layer.bottom_flatness, 0.0..=1.0, "0 a rounded base, 1 a flat one");
        ch |= drag32(ui, "Draw distance", &mut layer.max_distance, 100.0, "metres the volume is drawn to; 0 = auto");
    });
    egui::CollapsingHeader::new("Lighting").id_salt("cloud_light").show(ui, |ui| {
        ch |= slide(ui, "Forward", &mut layer.forward_g, 0.0..=0.99, "how strongly light scatters on through the cloud");
        ch |= slide(ui, "Back", &mut layer.back_g, 0.0..=0.99, "how strongly light scatters back toward the sun");
        ch |= slide(ui, "Back share", &mut layer.lobe_mix, 0.0..=1.0, "the back lobe's share of the two");
        ch |= drag32(ui, "Silver lining", &mut layer.silver_lining, 0.01, "the bright rim of a cloud in front of the sun");
        ch |= slide(ui, "Silver spread", &mut layer.silver_spread, 0.01..=1.0, "how wide the silver lining spreads");
        ch |= drag32(ui, "Absorption", &mut layer.absorption, 0.01, "how much light the cloud swallows");
        ch |= drag32(ui, "Scattering", &mut layer.scattering, 0.01, "how much light it scatters");
        ch |= slide(ui, "Powder", &mut layer.powder, 0.0..=1.0, "the dark rims of a heap seen away from the sun");
        ch |= slide(ui, "Multi scatter", &mut layer.multi_scatter, 0.0..=1.0, "light bouncing deep into thick cloud");
        ch |= colour(ui, "Sky light", &mut layer.ambient_top, "a multiplier on the sky's light from above");
        ch |= colour(ui, "Ground light", &mut layer.ambient_bottom, "a multiplier on the ground's light from below");
        ch |= colour(ui, "Tint", &mut layer.tint, "the cloud's colour in full light");
        ch |= slide(ui, "Darkness", &mut layer.darkness, 0.0..=1.0, "0 fair weather, 1 a storm");
        ui.horizontal_wrapped(|ui| {
            ui.label("Light steps");
            ch |= ui.add(egui::Slider::new(&mut layer.light_steps, 1..=16)).on_hover_text("steps of the march toward the sun").changed();
        });
        ch |= drag32(ui, "Light reach", &mut layer.light_distance, 1.0, "how far toward the sun a sample looks for shade; 0 = auto");
    });
    if ch {
        layer.clamp();
    }
    ch
}
