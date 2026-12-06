use bevy::{
    camera::MainPassResolutionOverride,
    core_pipeline::prepass::DeferredPrepass,
    light::IrradianceVolume,
    pbr::{MeshViewBindGroup, RenderViewLightProbes},
    render::view::{ExtractedView, RetainedViewEntity},
};
use bevy_pbr::deferred::{DeferredDiagnosticError, DeferredFrameDiagnostic};

use super::*;

pub(super) fn layout(modes: &[Mode]) -> ([u32; 8], u32) {
    // All producer pixels share one coverage marker. The offset zero also
    // doubles as "skip this channel" in the producer uniform.
    let mut offsets = [0; 8];
    let mut stride = 1;
    for &mode in modes {
        if let Some(slot) = mode.slot() {
            offsets[slot] = stride;
            stride += mode.words() as u32 - 1;
        }
    }
    (offsets, stride)
}

pub(super) fn prepare(world: &mut World, eye: Entity, (offsets, stride): ([u32; 8], u32)) {
    if stride > 1 {
        let view_id = RetainedViewEntity::new(eye.into(), None, 0);
        let mut views = world.query_filtered::<
            (&ExtractedView, Option<&MainPassResolutionOverride>),
            With<DeferredPrepass>,
        >();
        if let Some((view, resolution)) = views
            .iter(world)
            .find(|(view, _)| view.retained_view_entity == view_id)
        {
            let size = resolution.map_or(view.viewport.zw(), |resolution| resolution.0);
            let rect = view.viewport.xy().extend(size.x).extend(size.y);
            world.insert_resource(DeferredFrameDiagnostic {
                view: view_id,
                rect,
                offsets,
                stride,
                result: Ok(None),
            });
        }
    }
}

pub(super) fn producer_error(error: DeferredDiagnosticError) -> Availability {
    match error {
        DeferredDiagnosticError::Unsupported(reason) => Availability::unsupported(reason),
        DeferredDiagnosticError::Pending(reason) => Availability::pending(reason),
        DeferredDiagnosticError::Failed(reason) => Availability::new(Status::Failed, Some(reason)),
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct GiReceipt {
    /// Includes authored probe atlases. Coverage is the shader's aggregate.
    pub bound_atlas_slots: usize,
    pub runtime_generation: Option<u64>,
    pub runtime_probe_entity: Option<u64>,
    pub runtime_binding_slot: Option<usize>,
    pub runtime_probe_intensity: Option<f32>,
}

pub(super) fn gi_receipt(
    eye: Entity,
    uses_irradiance_volumes: bool,
    publication: Option<&crate::rtgi::Published>,
    probes: Option<&RenderViewLightProbes<IrradianceVolume>>,
    binding: Option<&MeshViewBindGroup>,
) -> Result<GiReceipt, Availability> {
    let atlas_slots = probes.map_or(0, RenderViewLightProbes::active_irradiance_bindings);
    if !uses_irradiance_volumes {
        if atlas_slots > 0 {
            return Err(Availability::unsupported(
                "the selected deferred lighting variant does not sample irradiance volumes",
            ));
        }
        if publication.is_some() {
            return Err(Availability::pending(
                "no current runtime irradiance atlas bound to the selected view",
            ));
        }
        return Err(Availability::new(
            Status::Disabled,
            Some("no irradiance volume for the selected view"),
        ));
    }
    let runtime = publication.and_then(|published| {
        let (generation, entity, atlas) = published.diagnostic_volume(eye)?;
        let probe = probes?.active_coverage_probe(entity.into(), atlas)?;
        binding?;
        Some((generation, entity, probe))
    });
    if atlas_slots == 0 || binding.is_none() {
        return Err(if publication.is_some() {
            Availability::pending("runtime irradiance has no active atlas for this view")
        } else {
            Availability::new(
                Status::Disabled,
                Some("no irradiance volume for the selected view"),
            )
        });
    }
    Ok(GiReceipt {
        bound_atlas_slots: atlas_slots,
        runtime_generation: runtime.map(|(generation, _, _)| generation),
        runtime_probe_entity: runtime.map(|(_, probe, _)| probe.to_bits()),
        runtime_binding_slot: runtime.map(|(_, _, probe)| probe.binding),
        runtime_probe_intensity: runtime.map(|(_, _, probe)| probe.intensity),
    })
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ShadowSource {
    Cascade,
    CertifiedRaySegment,
    BeyondCascades,
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct ShadowSample {
    pub visibility: f32,
    pub source: ShadowSource,
    pub directional_light_index: u32,
    pub cascade_index: Option<u32>,
    pub next_cascade_weight: Option<f32>,
}

pub(super) fn sample(mode: Mode, words: &[u32]) -> Sample {
    let reason = match words[0] {
        0 => None,
        1 => Some("opaque depth clear"),
        2 => Some("visible opaque surface did not write the selected deferred path"),
        3 => Some("the deferred depth differs from the main opaque depth"),
        4 => Some("deferred source ownership is ambiguous inside a coplanar portal aperture"),
        5 => Some("unlit deferred material bypassed PBR lighting"),
        6 => Some("depth neighborhood cannot establish a consistent face"),
        7 => Some("the surface does not receive shadow maps from a directional light"),
        _ => Some("unrecognized deferred pixel coverage"),
    };
    if let Some(reason) = reason {
        return Sample::empty(Availability::new(Status::Uncovered, Some(reason)));
    }
    let f = |slot: usize| f32::from_bits(words[slot]);
    let value = match mode {
        Mode::Roughness | Mode::Metallic | Mode::GiCoverage if f(1).is_finite() => {
            Value::Scalar(f(1))
        }
        Mode::Shadow if f(1).is_finite() && f(5).is_finite() => {
            let source = match words[2] {
                1 => ShadowSource::Cascade,
                2 => ShadowSource::CertifiedRaySegment,
                3 => ShadowSource::BeyondCascades,
                _ => {
                    return Sample::empty(Availability::new(
                        Status::Failed,
                        Some("unrecognized directional shadow source"),
                    ));
                }
            };
            let cascade = matches!(source, ShadowSource::Cascade);
            Value::Shadow(ShadowSample {
                visibility: f(1),
                source,
                directional_light_index: words[3],
                cascade_index: cascade.then_some(words[4]),
                // The cascade selector uses -1 when no secondary cascades are sampled.
                next_cascade_weight: cascade.then_some(f(5).max(0.)),
            })
        }
        Mode::BaseColor
        | Mode::ShadingNormal
        | Mode::GeometricNormal
        | Mode::Direct
        | Mode::Indirect
            if (1..=3).all(|slot| f(slot).is_finite()) =>
        {
            Value::Vector([f(1), f(2), f(3)])
        }
        _ => {
            return Sample::empty(Availability::new(
                Status::Failed,
                Some("nonfinite shader sample"),
            ));
        }
    };
    Sample::new(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn producer_layout_only_reserves_the_requested_fields() {
        let (offsets, stride) = layout(&[
            Mode::Final,
            Mode::Shadow,
            Mode::Roughness,
            Mode::GeometricNormal,
        ]);
        assert_eq!(offsets, [0, 6, 0, 0, 0, 0, 0, 1]);
        assert_eq!(stride, 7);
    }

    #[test]
    fn covered_zero_is_distinct_from_a_missing_or_unlit_writer() {
        for mode in [Mode::Roughness, Mode::GiCoverage] {
            assert!(matches!(
                sample(mode, &[0, 0]).value,
                Some(Value::Scalar(0.))
            ));
            assert_eq!(sample(mode, &[2, 0]).availability.status, Status::Uncovered);
            assert_eq!(sample(mode, &[5, 0]).availability.status, Status::Uncovered);
        }
        let single_cascade = sample(Mode::Shadow, &[0, 0, 1, 0, 0, (-1f32).to_bits()]);
        assert!(matches!(
            single_cascade.value,
            Some(Value::Shadow(ShadowSample {
                next_cascade_weight: Some(0.),
                ..
            }))
        ));
        let shadow = sample(Mode::Shadow, &[0, 0, 1, 0, 0, 0.25f32.to_bits()]);
        assert!(matches!(
            shadow.value,
            Some(Value::Shadow(ShadowSample {
                visibility: 0.,
                cascade_index: Some(0),
                next_cascade_weight: Some(0.25),
                ..
            }))
        ));
    }
}
