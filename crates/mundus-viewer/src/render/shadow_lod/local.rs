//! Independent geometry for the physical point faces and spot slices.

use bevy::{
    camera::primitives::Aabb,
    diagnostic::FrameCount,
    math::{Affine3A, Vec3A},
    pbr::{
        CompactShadowTier, ExtractedPointLight, LightEntity, LocalShadowGroupCommands,
        PrepareLocalShadowGeometry, Shadow, StaticMeshInstanceBuffers, StaticMeshShadowLods,
    },
    platform::collections::{HashMap, HashSet},
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        mesh::{RenderMesh, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_phase::ViewBinnedRenderPhases,
        view::ExtractedView,
    },
};

use mundus_world::MeshLod;

use crate::geometry::{MeshStream, shadow::TierShadowMaterial};

#[derive(Resource)]
struct Casters {
    budget_texels: f64,
    requested: HashSet<AssetId<Mesh>>,
    source: HashMap<AssetId<Mesh>, CasterLods>,
}

#[derive(Default)]
struct CasterLods {
    source_level: usize,
    authored: Vec<MeshLod>,
    resident: Vec<(usize, AssetId<Mesh>, f32)>,
    materials: Vec<TierShadowMaterial>,
}

impl CasterLods {
    fn compatible(&self, level: usize) -> bool {
        self.materials.is_empty()
            || self.materials[self.source_level].compatible(self.materials[level])
    }

    fn preferred_alternate(&self, error_limit: f64) -> Option<usize> {
        let (level, _) = self
            .authored
            .iter()
            .enumerate()
            .rev()
            .find(|&(level, lod)| self.compatible(level) && f64::from(lod.error) <= error_limit)?;
        (level != self.source_level).then_some(level)
    }
}

pub(crate) fn install(app: &mut App, budget_texels: f32) {
    app.sub_app_mut(RenderApp)
        .init_resource::<StaticMeshShadowLods>()
        .insert_resource(Casters {
            budget_texels: f64::from(budget_texels),
            requested: HashSet::default(),
            source: HashMap::default(),
        })
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            prepare
                .after(RenderSystems::Prepare)
                .after(super::PrepareShadowLods)
                .after(super::products::PublishCompactShadow)
                .before(RenderSystems::Render),
        );
}

fn extract(meshes: Extract<Res<MeshStream>>, mut casters: ResMut<Casters>) {
    let Casters {
        requested, source, ..
    } = &mut *casters;
    source.retain(|mesh, _| requested.contains(mesh));
    for &mesh in requested.iter() {
        if let Some((asset, source_level)) = meshes.caster_asset(mesh) {
            let levels = source.entry(mesh).or_default();
            meshes.resident_shadow_levels(&asset.id, &mut levels.resident);
            if levels
                .resident
                .iter()
                .any(|&(level, handle, _)| level == source_level && handle == mesh)
            {
                levels.source_level = source_level;
                levels.authored.clear();
                levels.authored.extend_from_slice(&asset.lods);
                levels.materials.clear();
                levels
                    .materials
                    .extend_from_slice(meshes.shadow_materials(&asset.id));
            } else {
                source.remove(&mesh);
            }
        } else {
            source.remove(&mesh);
        }
    }
}

fn prepare(
    views: Query<(Entity, &LightEntity, &ExtractedView)>,
    lights: Query<&ExtractedPointLight>,
    frame: Res<FrameCount>,
    phases: Res<ViewBinnedRenderPhases<Shadow>>,
    commands: Res<LocalShadowGroupCommands>,
    groups: Res<StaticMeshInstanceBuffers>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    mut choices: ResMut<StaticMeshShadowLods>,
    mut compact: PrepareLocalShadowGeometry,
    mut casters: ResMut<Casters>,
) {
    choices.begin_if_needed(frame.0);
    compact.begin(frame.0);
    let Casters {
        budget_texels,
        requested,
        source,
    } = &mut *casters;
    requested.clear();
    for (entity, light, view) in &views {
        let light_entity = match light {
            LightEntity::Point { light_entity, .. } | LightEntity::Spot { light_entity } => {
                *light_entity
            }
            LightEntity::Directional { .. } => continue,
        };
        let Ok(light) = lights.get(light_entity) else {
            continue;
        };
        let Some(phase) = phases.get(&view.retained_view_entity) else {
            continue;
        };
        choices.add_view(entity);
        compact.begin_layer(
            frame.0,
            entity,
            light_entity,
            view.retained_view_entity,
            phase,
        );
        for ((batch, key), bin) in &phase.non_mesh_items {
            if !commands.is_group(batch.draw_function) {
                compact.reject_layer(entity);
                continue;
            }
            for (&main, &render) in &bin.entities {
                let preferred = groups.local_shadow_group(main).and_then(|group| {
                requested.insert(group.source.mesh);
                let levels = source.get(&group.source.mesh)?;
                let error_limit = allowed_error(
                    view,
                    light.shadow_map_near_z,
                    &group.aabb,
                    &group.world_from_local,
                    group.max_scale,
                    *budget_texels,
                )?;
                let mut fallback_level = levels.source_level;
                for &(level, target, error) in &levels.resident {
                    if !levels.compatible(level) || f64::from(error) > error_limit {
                        continue;
                    }
                    if target == group.source.mesh {
                        break;
                    }
                    if choices.try_insert_caster_group(
                        entity,
                        main,
                        group.source,
                        target,
                        &meshes,
                        &allocator,
                    ) {
                        fallback_level = level;
                        debug!(frame = frame.0, ?entity, ?main, source = ?group.source.mesh, ?target,
                            error_m = error, error_limit_m = error_limit, "selected local caster tier");
                        break;
                    }
                }
                    levels.preferred_alternate(error_limit)
                        .filter(|&level| level != fallback_level)
                        .map(CompactShadowTier::Authored)
                        .or_else(|| compact.generated_preference(group.source.mesh, error_limit))
                });
                compact.prepare(
                    entity,
                    main,
                    render,
                    light_entity,
                    view.retained_view_entity,
                    batch,
                    key,
                    preferred,
                    &choices,
                    &groups,
                    &meshes,
                    &allocator,
                );
            }
        }
        compact.finish_layer(entity);
    }
}

fn allowed_error(
    view: &ExtractedView,
    near: f32,
    bounds: &Aabb,
    world_from_local: &Affine3A,
    scale: f64,
    budget_texels: f64,
) -> Option<f64> {
    let forward = Vec3A::from(*view.world_from_view.forward());
    let center = world_from_local.transform_point3a(bounds.center);
    let direction_local = world_from_local.matrix3.transpose() * forward;
    let support = direction_local
        .abs()
        .as_dvec3()
        .dot(bounds.half_extents.as_dvec3());
    let center_depth =
        (center.as_dvec3() - view.world_from_view.translation().as_dvec3()).dot(forward.as_dvec3());
    let nearest = center_depth - support;
    let focal = [view.clip_from_view.x_axis.x, view.clip_from_view.y_axis.y].map(f64::from);
    let extent = [view.viewport.z, view.viewport.w].map(f64::from);
    let max_world_error = world_error(nearest, f64::from(near), focal, extent, budget_texels)?;
    let error_limit = max_world_error / scale;
    (error_limit.is_finite() && error_limit >= 0. && scale > 0.).then_some(error_limit)
}

fn world_error(
    nearest: f64,
    near: f64,
    focal: [f64; 2],
    extent: [f64; 2],
    texels: f64,
) -> Option<f64> {
    if !nearest.is_finite()
        || !near.is_finite()
        || nearest <= near
        || near <= 0.
        || !focal
            .iter()
            .chain(&extent)
            .all(|v| v.is_finite() && *v > 0.)
    {
        return None;
    }
    // Bound perspective displacement per screen axis at the edge of the
    // shadow frustum. An error d contributes at most
    // (focal_pixels * sqrt(1 + tan(half_fov)^2)) * d / (nearest - d).
    let factor = (0..2)
        .map(|axis| 0.5 * extent[axis] * focal[axis].hypot(1.))
        .fold(0., f64::max);
    Some((texels * nearest / (factor + texels)).min(nearest - near))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_authored_preferred_tier_can_be_absent_from_color_residency() {
        let mut levels = CasterLods {
            source_level: 1,
            authored: [(12, 0.), (6, 0.25), (3, 0.5)]
                .into_iter()
                .map(|(indices, error)| MeshLod {
                    vertices: indices,
                    indices,
                    error,
                })
                .collect(),
            resident: vec![(1, AssetId::default(), 0.25)],
            materials: Vec::new(),
        };
        assert_eq!(levels.preferred_alternate(0.6), Some(2));
        assert_eq!(levels.preferred_alternate(0.25), None);
        assert_eq!(levels.preferred_alternate(0.1), Some(0));

        levels.materials = vec![
            TierShadowMaterial::Mask(0),
            TierShadowMaterial::Mask(0),
            TierShadowMaterial::Opaque,
        ];
        assert_eq!(levels.preferred_alternate(0.6), None);
        assert_eq!(levels.preferred_alternate(0.1), Some(0));
        levels.materials[0] = TierShadowMaterial::Mask(1);
        assert_eq!(levels.preferred_alternate(0.1), None);
    }

    #[test]
    fn perspective_error_respects_physical_map_depth_resolution_and_cone() {
        let limit = |depth, focal, resolution| {
            world_error(depth, 0.2, [focal; 2], [resolution; 2], 0.5).unwrap()
        };
        assert!(limit(20., 1., 1024.) > limit(5., 1., 1024.));
        assert!(limit(20., 1., 1024.) > limit(20., 1., 2048.));
        assert!(limit(20., 1., 1024.) > limit(20., 4., 1024.));
        assert!(limit(0.20001, 1., 1024.) < 0.000011);
        assert_eq!(world_error(0.1, 0.2, [1.; 2], [1024.; 2], 0.5), None);
    }
}
