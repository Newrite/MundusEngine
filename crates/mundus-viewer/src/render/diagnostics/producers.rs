use bevy::{
    pbr::{PlanarWaterReceiver, ViewShadowBindings},
    prelude::*,
    render::{
        render_phase::{GeometryPassReceipt, GeometryPassState, ReflectionGeometry},
        render_resource::{TextureId, TextureView},
    },
};
use serde::Serialize;

use super::{Availability, Mode, Plane, Sample, Status, Value, world};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct ShadowKey {
    pub light: u64,
    pub cascade: u32,
    pub layer: u32,
}

impl ShadowKey {
    pub(super) fn label(self) -> String {
        format!(
            "Light {} · C{} · layer {}",
            self.light, self.cascade, self.layer
        )
    }
}

#[derive(Clone, Copy)]
pub(super) enum ShadowChoice {
    Exact(ShadowKey),
    Layer(u32),
}

impl ShadowChoice {
    fn matches(self, key: ShadowKey) -> bool {
        match self {
            Self::Exact(selected) => selected == key,
            Self::Layer(layer) => layer == key.layer,
        }
    }
}

fn select_shadow(
    passes: &[GeometryPassReceipt],
    eye: Entity,
    atlas: TextureId,
    selection: Option<ShadowChoice>,
) -> Option<(ShadowKey, &GeometryPassReceipt)> {
    // When the renderer extends a cascade in a late pass, the last receipt
    // describes the final contents of that layer at the point of observation.
    passes
        .iter()
        .rev()
        .filter_map(|pass| {
            let retained = pass.view.retained;
            let depth = pass.directional?;
            if depth.atlas != atlas || retained.auxiliary_entity?.id() != eye {
                return None;
            }
            let key = ShadowKey {
                light: retained.main_entity.id().to_bits(),
                cascade: retained.subview_index,
                layer: depth.layer,
            };
            selection
                .is_none_or(|selected| selected.matches(key))
                .then_some((key, pass))
        })
        .min_by_key(|(key, _)| (key.layer, key.light, key.cascade))
}

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Receipt {
    CasterDepth {
        key: ShadowKey,
        atlas_id: u32,
        view: u64,
        size: [u32; 2],
        clip_from_world: [[f32; 4]; 4],
        #[serde(flatten)]
        state: ShadowState,
    },
    ReflectionExport {
        export_kind: ReflectionKind,
        view: u64,
        camera: u64,
        revision: u64,
        size: [u32; 2],
        receiver: u64,
        source_viewport: [u32; 4],
        history_reprojected: bool,
        history_candidate_render_frame: Option<u32>,
        world_from_view: [[f32; 4]; 4],
        clip_from_view: [[f32; 4]; 4],
    },
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReflectionKind {
    Mirror,
    ScreenWaterDonor,
}

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "depth_state", rename_all = "snake_case")]
pub(super) enum ShadowState {
    Current,
    Clear,
    Retained { source_render_frame: u32 },
    Restored { source_render_frame: u32 },
    SeedAndCurrent { generation: u64 },
}

impl From<GeometryPassState> for ShadowState {
    fn from(state: GeometryPassState) -> Self {
        match state {
            GeometryPassState::Raster => Self::Current,
            GeometryPassState::ClearOnly => Self::Clear,
            GeometryPassState::Retained { source_frame } => Self::Retained {
                source_render_frame: source_frame,
            },
            GeometryPassState::Restored { source_frame } => Self::Restored {
                source_render_frame: source_frame,
            },
            GeometryPassState::RasterWithDepthSeed { generation, .. } => {
                Self::SeedAndCurrent { generation }
            }
        }
    }
}

impl ShadowState {
    fn source_frame(self, current: u32) -> u32 {
        match self {
            Self::Retained {
                source_render_frame,
            }
            | Self::Restored {
                source_render_frame,
            } => source_render_frame,
            _ => current,
        }
    }

    pub(super) fn has_current_rows(self) -> bool {
        matches!(self, Self::Current | Self::SeedAndCurrent { .. })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum ProbePlane {
    CasterDepth {
        key: ShadowKey,
        atlas_id: u32,
        view: u64,
        size: [u32; 2],
    },
    ReflectionExport {
        view: u64,
        camera: u64,
        revision: u64,
        size: [u32; 2],
    },
}

impl Receipt {
    pub(super) fn title_lines(self, current: u32) -> Vec<String> {
        match self {
            Self::CasterDepth { key, state, .. } => {
                let depth = match state {
                    ShadowState::Current => format!("Current raster · source frame {current}"),
                    ShadowState::Clear => format!("Cleared layer · frame {current}"),
                    ShadowState::Retained {
                        source_render_frame,
                    } => format!("Retained depth · source frame {source_render_frame}"),
                    ShadowState::Restored {
                        source_render_frame,
                    } => format!("Restored depth · source frame {source_render_frame}"),
                    ShadowState::SeedAndCurrent { generation } => {
                        format!("Seed generation {generation} + frame {current} caster draws")
                    }
                };
                vec![key.label(), depth]
            }
            Self::ReflectionExport {
                export_kind: ReflectionKind::Mirror,
                camera,
                revision,
                world_from_view,
                ..
            } => vec![
                format!("Mirror {camera} · link generation {revision} · source frame {current}"),
                format!(
                    "Reflected eye y = {:.2} m · reciprocal water binding",
                    world_from_view[3][1]
                ),
            ],
            Self::ReflectionExport {
                export_kind: ReflectionKind::ScreenWaterDonor,
                revision,
                history_candidate_render_frame,
                ..
            } => vec![
                format!(
                    "MainEye opaque export · space revision {revision} · source frame {current}"
                ),
                if let Some(history) = history_candidate_render_frame {
                    format!("Current depth · RGB can use a reprojected candidate from frame {history}")
                } else {
                    "Current opaque RGB and depth · bound water SSR donor".into()
                },
            ],
        }
    }

    pub(super) fn legend(self) -> &'static str {
        match self {
            Self::CasterDepth { .. } => {
                "Light-space reverse Z · checkered clear depth · blue bounds are separate group context"
            }
            Self::ReflectionExport {
                export_kind: ReflectionKind::Mirror,
                ..
            } => "Mirror opaque RGB · probe gives the mirror camera’s depth in metres · checkered clear depth",
            Self::ReflectionExport {
                export_kind: ReflectionKind::ScreenWaterDonor,
                ..
            } => {
                "Bound SSR donor RGB · probe gives donor depth in metres · checkered clear depth"
            }
        }
    }

    pub(super) fn probe_plane(self) -> ProbePlane {
        match self {
            Self::CasterDepth {
                key,
                atlas_id,
                view,
                size,
                ..
            } => ProbePlane::CasterDepth {
                key,
                atlas_id,
                view,
                size,
            },
            Self::ReflectionExport {
                view,
                camera,
                revision,
                size,
                ..
            } => ProbePlane::ReflectionExport {
                view,
                camera,
                revision,
                size,
            },
        }
    }

    pub(super) fn size(self) -> UVec2 {
        UVec2::from_array(match self {
            Self::CasterDepth { size, .. } | Self::ReflectionExport { size, .. } => size,
        })
    }
}

pub(super) struct Source {
    pub texture: TextureView,
    pub receipt: Receipt,
    pub frame: u32,
}

pub(super) struct Inputs<'a> {
    pub eye: Entity,
    pub render_eye: Entity,
    pub frame: u32,
    pub shadow_bindings: Option<&'a ViewShadowBindings>,
    pub mirror_link: Option<&'a PlanarWaterReceiver>,
    pub passes: &'a [GeometryPassReceipt],
    pub reflection: &'a ReflectionGeometry,
    pub world: &'a world::Inputs,
}

impl Inputs<'_> {
    pub(super) fn source(
        &self,
        mode: Mode,
        selection: Option<ShadowChoice>,
    ) -> Result<Source, Availability> {
        if mode == Mode::ShadowLod {
            return self.shadow(selection);
        }
        let planar = mode == Mode::ReflectionLod;
        let export = if planar {
            &self.reflection.planar
        } else {
            &self.reflection.screen
        };
        let Some(export) = export.as_ref().filter(|export| {
            if planar {
                self.mirror_link.is_some_and(|receiver| {
                    let link = receiver.0;
                    link.eye == self.eye
                        && link.mirror == export.camera.id()
                        && link.revision == export.generation
                })
            } else {
                export.camera.id() == self.eye && export.view == self.render_eye
            }
        }) else {
            return Err(self.world.missing_reflection_source(planar));
        };
        let source_frame = export.source_render_frame.filter(|&frame| frame == self.frame)
            .ok_or(Availability::pending("opaque source export has not written depth this frame"))?;
        if !export.reciprocal || !self.reflection.is_bound(self.render_eye, export, planar) {
            return Err(Availability::new(
                Status::Disabled,
                Some(if planar {
                    "reciprocal mirror export is not the eye's bound water source"
                } else {
                    "main opaque export is not bound for water SSR"
                }),
            ));
        }
        let kind = if planar {
            ReflectionKind::Mirror
        } else {
            ReflectionKind::ScreenWaterDonor
        };
        Ok(Source {
            texture: export.texture.clone(),
            frame: source_frame,
            receipt: Receipt::ReflectionExport {
                export_kind: kind,
                view: export.view.to_bits(),
                camera: export.camera.id().to_bits(),
                revision: export.generation,
                size: export.size,
                receiver: self.eye.to_bits(),
                source_viewport: export.viewport,
                history_reprojected: export.history_candidate_render_frame.is_some(),
                history_candidate_render_frame: export.history_candidate_render_frame,
                world_from_view: export.world_from_view,
                clip_from_view: export.clip_from_view,
            },
        })
    }

    fn shadow(&self, selection: Option<ShadowChoice>) -> Result<Source, Availability> {
        let texture = self
            .shadow_bindings
            .map(|bindings| &bindings.directional_light_depth_texture)
            .ok_or(Availability::pending(
                "directional atlas binding is preparing",
            ))?;
        let (key, pass) = select_shadow(self.passes, self.eye, texture.id(), selection).ok_or(
            Availability::new(
                Status::Disabled,
                Some(if selection.is_some() {
                    "selected light and cascade have no depth source for this camera"
                } else {
                    "no directional caster depth was published for this camera"
                }),
            ),
        )?;
        if key.layer >= texture.depth_or_array_layers()
            || texture.sample_count() != 1
            || !texture
                .usage()
                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        {
            return Err(Availability::unsupported(
                "selected directional depth layer cannot be sampled",
            ));
        }
        let state = ShadowState::from(pass.state);
        let source = pass
            .directional
            .expect("the selector qualified the exact depth source");
        Ok(Source {
            texture: texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("selected caster depth layer"),
                dimension: Some(wgpu::TextureViewDimension::D2),
                aspect: wgpu::TextureAspect::DepthOnly,
                base_mip_level: 0,
                mip_level_count: Some(1),
                base_array_layer: key.layer,
                array_layer_count: Some(1),
                ..default()
            }),
            frame: state.source_frame(self.frame),
            receipt: Receipt::CasterDepth {
                key,
                atlas_id: std::num::NonZeroU32::from(source.atlas).get(),
                view: pass.view.view.to_bits(),
                size: [texture.width(), texture.height()],
                clip_from_world: source.clip_from_world,
                state,
            },
        })
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct ReflectionSample {
    pub rgb: [f32; 3],
    pub depth_m: f32,
}

pub(super) fn sample(plane: &Plane, index: usize) -> Sample {
    let absent = Availability::new(
        Status::Uncovered,
        Some("source depth is clear or outside the image"),
    );
    if plane.mode == Mode::ShadowLod {
        let depth = f32::from_bits(plane.words[index]);
        return if depth > 0. && depth <= 1. {
            Sample::new(Value::Scalar(depth))
        } else {
            Sample::empty(absent)
        };
    }
    let [r, g, b, depth_m] = std::array::from_fn(|i| f32::from_bits(plane.words[index + i]));
    if depth_m > 0. && [r, g, b, depth_m].into_iter().all(f32::is_finite) {
        Sample::new(Value::Reflection(ReflectionSample {
            rgb: [r, g, b],
            depth_m,
        }))
    } else {
        Sample::empty(absent)
    }
}

fn fitted_extent(viewport: Vec2, source: Vec2) -> Vec2 {
    source * (viewport / source).min_element()
}

/// Coordinate fit shared by the preview, export and point probe labels.
pub(super) fn fit(viewport: Vec2, source: UVec2) -> [Vec2; 2] {
    let extent = fitted_extent(viewport, source.as_vec2());
    let min = (viewport - extent) * 0.5;
    [min, min + extent]
}

pub(super) fn texel(pixel: UVec2, viewport: UVec2, source: UVec2) -> Option<UVec2> {
    let viewport = viewport.as_vec2();
    let fitted = fitted_extent(viewport, source.as_vec2());
    // Match producer_pixel in readback.wgsl. Subtracting the fitted corners
    // instead can round the extent and change the selected integer texel.
    let uv = (pixel.as_vec2() + Vec2::splat(0.5) - (viewport - fitted) * 0.5) / fitted;
    (uv.cmpge(Vec2::ZERO).all() && uv.cmplt(Vec2::ONE).all())
        .then(|| (uv * source.as_vec2()).as_uvec2().min(source - UVec2::ONE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::render::{
        render_phase::{DirectionalGeometrySource, GeometryConsumer, GeometryView},
        view::RetainedViewEntity,
    };

    #[test]
    fn exact_cascade_selection_keeps_light_eye_atlas_and_final_writer() {
        let mut world = World::new();
        let eye = world.spawn_empty().id();
        let other_eye = world.spawn_empty().id();
        let sun = world.spawn_empty().id();
        let other_sun = world.spawn_empty().id();
        let atlas = TextureId::new();
        let other_atlas = TextureId::new();
        let make = |light: Entity, camera: Entity, atlas, layer, state, pass| {
            let mut receipt = GeometryPassReceipt::new(
                GeometryView {
                    consumer: GeometryConsumer::Directional,
                    view: camera,
                    retained: RetainedViewEntity::new(light.into(), Some(camera.into()), 1),
                    pass,
                },
                state,
            );
            receipt.directional = Some(DirectionalGeometrySource {
                atlas,
                layer,
                clip_from_world: Mat4::IDENTITY.to_cols_array_2d(),
            });
            receipt
        };
        let writer = GeometryPassState::Raster;
        let receipts = [
            make(sun, eye, atlas, 1, writer, "early"),
            make(other_sun, eye, atlas, 4, writer, "second light"),
            make(sun, eye, atlas, 1, writer, "late"),
            make(sun, other_eye, atlas, 1, writer, "other eye"),
            make(sun, eye, other_atlas, 1, writer, "other atlas"),
        ];
        let key = ShadowKey {
            light: sun.to_bits(),
            cascade: 1,
            layer: 1,
        };
        let (_, selected) =
            select_shadow(&receipts, eye, atlas, Some(ShadowChoice::Exact(key))).unwrap();
        assert_eq!(selected.view.pass, "late");
        let key = ShadowKey {
            light: other_sun.to_bits(),
            layer: 4,
            ..key
        };
        let (_, selected) =
            select_shadow(&receipts, eye, atlas, Some(ShadowChoice::Exact(key))).unwrap();
        assert_eq!(selected.view.pass, "second light");
        assert!(
            select_shadow(
                &receipts,
                eye,
                atlas,
                Some(ShadowChoice::Exact(ShadowKey { layer: 1, ..key }))
            )
            .is_none()
        );
    }

    #[test]
    fn historical_depth_keeps_its_source_frame_and_hides_current_rows() {
        for state in [
            GeometryPassState::Retained { source_frame: 72 },
            GeometryPassState::Restored { source_frame: 72 },
        ] {
            let state = ShadowState::from(state);
            assert_eq!(state.source_frame(81), 72);
            assert!(!state.has_current_rows());
            let receipt = Receipt::CasterDepth {
                key: ShadowKey {
                    light: 1,
                    cascade: 2,
                    layer: 2,
                },
                atlas_id: 3,
                size: [512, 512],
                clip_from_world: Mat4::IDENTITY.to_cols_array_2d(),
                view: 5,
                state,
            };
            assert!(receipt.title_lines(81)[1].ends_with("source frame 72"));
            assert_eq!(
                serde_json::to_value(receipt).unwrap()["source_render_frame"],
                72
            );
        }
        let state = ShadowState::from(GeometryPassState::RasterWithDepthSeed {
            generation: 18,
            covered_groups: 45,
        });
        assert!(state.has_current_rows());
        assert_eq!(state.source_frame(81), 81);
    }

    #[test]
    fn producer_texels_match_the_shader_at_fractional_fit_edges() {
        let wide = texel(
            UVec2::new(124, 400),
            UVec2::new(1050, 801),
            UVec2::new(525, 401),
        ).unwrap();
        assert_eq!(wide.x, 62);

        let tall = texel(
            UVec2::new(250, 441),
            UVec2::new(503, 883),
            UVec2::new(252, 442),
        ).unwrap();
        assert_eq!(tall.y, 221);
    }

    #[test]
    fn fitted_producer_coordinates_exclude_letterboxing() {
        let viewport = UVec2::new(300, 200);
        let source = UVec2::splat(1024);
        assert_eq!(texel(UVec2::new(49, 0), viewport, source), None);
        assert_eq!(
            texel(UVec2::new(50, 0), viewport, source),
            Some(UVec2::splat(2))
        );
        assert_eq!(
            texel(UVec2::new(249, 199), viewport, source),
            Some(UVec2::splat(1021))
        );
        assert_eq!(texel(UVec2::new(250, 199), viewport, source), None);
    }
}
