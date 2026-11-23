//! Observe the last sampler-visible skin atlas and revoke that exact allocation.
use crate::rtgi::{Published, atlas, view::Volume};
use bevy::{
    core_pipeline::schedule::camera_driver,
    diagnostic::FrameCount,
    light::IrradianceVolume,
    pbr::RenderViewLightProbes,
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        render_asset::RenderAssets,
        renderer::RenderGraph,
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, RetainedViewEntity},
    },
};

type ViewProbes = RenderViewLightProbes<IrradianceVolume>;

#[derive(Clone, Copy)]
struct Bound {
    generation: u64,
    frame: u32,
    eye: Entity,
    probe: Entity,
    asset: AssetId<Image>,
    physical: atlas::Physical,
    active_views: usize,
}

impl Bound {
    fn same_publication(self, volume: &Volume) -> bool {
        self.generation == volume.generation
            && self.eye == volume.owner.eye
            && self.probe == volume.probe
            && self.asset == volume.atlas
            && self.physical == volume.physical
    }

    fn bindings<'a>(
        self,
        probes: &'a ViewProbes,
        images: &'a RenderAssets<GpuImage>,
    ) -> impl Iterator<Item = (MainEntity, AssetId<Image>)> + 'a {
        probes
            .binding_index_to_textures
            .iter()
            .copied()
            .filter(move |asset| {
                *asset == self.asset
                    || images
                        .get(*asset)
                        .is_some_and(|im| im.texture.id() == self.physical.texture)
            })
            .flat_map(move |asset| {
                probes
                    .main_entity_to_render_light_probe_index
                    .keys()
                    .copied()
                    .filter(move |entity| probes.active_coverage_probe(*entity, asset).is_some())
                    .map(move |entity| (entity, asset))
            })
    }
}

struct Retired {
    old: Bound,
    app_frame: u32,
    prepared: Option<(u32, usize)>,
}

#[derive(Default, Resource)]
struct RasterPose {
    bound: Option<Bound>,
    retired: Option<Retired>,
}

impl RasterPose {
    fn extract(&mut self, published: &Published, app_frame: u32) {
        if let Some(old) = self.bound
            && (published.rejected(old.generation)
                || published.expected != Some(old.generation)
                || published
                    .volume
                    .as_ref()
                    .is_none_or(|v| !old.same_publication(v)))
        {
            self.bound = None;
            self.retired = Some(Retired {
                old,
                app_frame,
                prepared: None,
            });
        }
    }
}

pub(super) fn install(app: &mut App) {
    app.sub_app_mut(RenderApp)
        .init_resource::<RasterPose>()
        .add_systems(
            ExtractSchedule,
            extract_retirement
                .after(super::extract_pose)
                .after(crate::rtgi::verify_mounted_skin),
        )
        .add_systems(
            Render,
            suppress_retired
                .after(atlas::suppress_replaced)
                .in_set(RenderSystems::PrepareMeshes),
        )
        .add_systems(RenderGraph, observe.before(camera_driver));
}

fn extract_retirement(
    frame: Extract<Res<FrameCount>>,
    published: Extract<Res<Published>>,
    mut raster: ResMut<RasterPose>,
) {
    raster.extract(&published, frame.0);
}

fn suppress_retired(
    frame: Res<FrameCount>,
    mut raster: ResMut<RasterPose>,
    images: Res<RenderAssets<GpuImage>>,
    mut views: Query<&mut ViewProbes>,
) {
    let Some(retired) = &mut raster.retired else {
        return;
    };
    let mut removed = 0;
    for mut probes in &mut views {
        // The usual rejection pass may already have set the inactive bit.
        // Retain the old physical identity even with no current publication.
        let active: Vec<_> = retired.old.bindings(&probes, &images).collect();
        for (probe, asset) in active {
            probes.suppress_coverage_volume(probe, asset);
            removed += 1;
        }
    }
    retired.prepared = Some((frame.0, removed));
}

fn observe(
    frame: Res<FrameCount>,
    mut raster: ResMut<RasterPose>,
    published: Res<Published>,
    images: Res<RenderAssets<GpuImage>>,
    views: Query<(&ExtractedView, &ViewProbes)>,
) {
    if let Some(retired) = raster.retired.take() {
        let old = retired.old;
        let active = views
            .iter()
            .map(|(_, p)| old.bindings(p, &images).count())
            .sum::<usize>();
        if let Some((prepared_frame, suppressed)) = retired.prepared
            && retired.app_frame == prepared_frame
            && prepared_frame == frame.0
            && active == 0
        {
            info!(
                "ray_irradiance skin_pose_raster_drop generation={} last_bound_frame={} app_frame={} prepared_frame={prepared_frame} render_frame={} eye={:?} probe={:?} atlas={:?} texture={:?} view={:?} views={} active={active} suppressed_in_prepare={suppressed}",
                old.generation,
                old.frame,
                retired.app_frame,
                frame.0,
                old.eye,
                old.probe,
                old.asset,
                old.physical.texture,
                old.physical.view,
                old.active_views
            );
        } else {
            error!(
                "ray_irradiance skin_pose_raster_audit_failed generation={} render_frame={} active={active}",
                old.generation, frame.0
            );
        }
    }
    let Some(v) = published.volume.as_ref().filter(|v| {
        v.owner.skin_pose.is_some()
            && published.expected == Some(v.generation)
            && v.owner.dispatch_current(&published, v.generation)
    }) else {
        return;
    };
    if !v.physical.matches(images.get(v.atlas)) {
        return;
    }
    let eye = RetainedViewEntity::new(v.owner.eye.into(), None, 0);
    let active_views = views
        .iter()
        .filter(|(view, p)| {
            view.retained_view_entity == eye
                && p.active_coverage_probe(v.probe.into(), v.atlas).is_some()
        })
        .count();
    if active_views == 0 {
        return;
    }
    if raster.bound.is_none_or(|past| !past.same_publication(v)) {
        info!(
            "ray_irradiance skin_pose_raster_bound generation={} render_frame={} eye={:?} probe={:?} atlas={:?} texture={:?} view={:?}",
            v.generation,
            frame.0,
            v.owner.eye,
            v.probe,
            v.atlas,
            v.physical.texture,
            v.physical.view
        );
    }
    raster.bound = Some(Bound {
        generation: v.generation,
        frame: frame.0,
        eye: v.owner.eye,
        probe: v.probe,
        asset: v.atlas,
        physical: v.physical,
        active_views,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_publication_preserves_the_last_physical_atlas_for_retirement() {
        let physical = atlas::Physical::test_value();
        let bound = Bound {
            generation: 17,
            frame: 20,
            eye: Entity::PLACEHOLDER,
            probe: Entity::PLACEHOLDER,
            asset: AssetId::invalid(),
            physical,
            active_views: 1,
        };
        let mut frame = RasterPose {
            bound: Some(bound),
            retired: None,
        };
        frame.extract(&Published::default(), 21);
        assert!(frame.bound.is_none());
        let retired = frame.retired.unwrap();
        assert_eq!(
            (retired.old.generation, retired.old.frame, retired.app_frame),
            (17, 20, 21)
        );
        assert_eq!(retired.old.physical, physical);
    }
}
