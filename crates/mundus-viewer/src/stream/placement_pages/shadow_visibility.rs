//! Publish conservative rigid page candidates for each physical directional eye.
use std::collections::{BTreeMap, BTreeSet};

use bevy::{
    camera::{
        primitives::{Aabb, CascadesFrusta, Frustum},
        visibility::NoAutoAabb,
    },
    light::{
        SimulationLightSystems,
        directional_shadow_candidates::{DirectionalShadowCandidateScopes, DirectionalShadowView},
        shadow_spatial::{
            PrepareShadowCasterCuts, ShadowCasterCuts, ShadowCasterPage, ShadowPageDomain,
            ShadowSpatialGeneration,
        },
    },
    math::{Affine3A, DVec3, Vec3A},
    pbr::StaticMeshInstances,
    prelude::*,
};
use mundus_world::{Bounds, PlacementPageId};

use super::{PageRoom, Stream};

/// Only the page roots with at least one verified current rigid member.
#[derive(Default)]
pub(in crate::stream) struct PageCasters {
    dirty: BTreeSet<PlacementPageId>,
    roots: BTreeMap<PlacementPageId, Entity>,
    generation: u64,
}

impl PageCasters {
    pub(in crate::stream) fn changed(&mut self, page: PlacementPageId) {
        self.dirty.insert(page);
    }
}

pub(crate) fn install(app: &mut App) {
    app.add_systems(
        PostUpdate,
        (register, publish).chain().in_set(PrepareShadowCasterCuts),
    )
    .add_systems(
        PostUpdate,
        trace_work
            .after(SimulationLightSystems::CheckLightVisibility)
            .run_if(|| bevy::log::tracing::enabled!(bevy::log::Level::DEBUG)),
    );
}

/// Source bounds are stored as f32 extrema. Account for the center/half-extent
/// rounding of actual batch AABBs. Ancestor padding is componentwise at least
/// that of every child, so a member admitted at a leaf fits all ancestors.
fn envelope(bounds: Bounds) -> Option<(DVec3, DVec3)> {
    let lo = Vec3::from_array(bounds.min).as_dvec3();
    let hi = Vec3::from_array(bounds.max).as_dvec3();
    if !lo.is_finite() || !hi.is_finite() || !lo.cmple(hi).all() {
        return None;
    }
    let padding = lo.abs().max(hi.abs()).max(DVec3::ONE) * (32. * f64::from(f32::EPSILON));
    Some((lo - padding, hi + padding))
}

fn contains(envelope: (DVec3, DVec3), caster: &Aabb) -> bool {
    let center = caster.center.as_dvec3();
    let half = caster.half_extents.as_dvec3();
    half.cmpge(DVec3::ZERO).all()
        && (center - half).cmpge(envelope.0).all()
        && (center + half).cmple(envelope.1).all()
}

/// Reuse the stock OBB/frustum test with its disabled light near plane. Round
/// the enclosing box outwards after converting its center back to f32.
fn lanes(bounds: Bounds, mask: u8, frusta: &[Frustum]) -> u8 {
    let Some((lo, hi)) = envelope(bounds) else {
        return mask;
    };
    let center = ((lo + hi) * 0.5).as_vec3a();
    let extent = (center.as_dvec3() - lo)
        .max(hi - center.as_dvec3())
        .as_vec3a();
    let half_extents = Vec3A::new(extent.x.next_up(), extent.y.next_up(), extent.z.next_up());
    if !center.is_finite() || !half_extents.is_finite() {
        return mask;
    }
    let bounds = Aabb {
        center,
        half_extents,
    };
    let mut surviving = mask;
    for (i, frustum) in frusta.iter().enumerate() {
        if mask & (1 << i) != 0
            && !frustum.intersects_obb(&bounds, &Affine3A::IDENTITY, false, true)
        {
            surviving &= !(1 << i);
        }
    }
    surviving
}

pub(super) fn register(
    mut commands: Commands,
    mut stream: ResMut<Stream>,
    draws: Query<(
        Option<&Aabb>,
        Option<&GlobalTransform>,
        Has<NoAutoAabb>,
        Has<StaticMeshInstances>,
        Option<&ShadowCasterPage>,
    )>,
) {
    if !stream.resident.values().any(|room| {
        room.pages
            .as_ref()
            .is_some_and(|p| !p.spatial.dirty.is_empty())
    }) {
        return;
    }
    for room in stream.resident.values_mut() {
        let Some(pages) = room.pages.as_mut() else {
            continue;
        };
        if pages.spatial.dirty.is_empty() {
            continue;
        }
        for id in std::mem::take(&mut pages.spatial.dirty) {
            let previous = pages.spatial.roots.remove(&id);
            let Some(page) = pages.resident.get(&id) else {
                continue;
            };
            let range = page.draws.static_draws.start
                ..page.draws.static_draws.start + page.draws.static_draws.counts.len();
            let descriptor = pages
                .source
                .index_of(id)
                .map(|i| pages.source.descriptor(i));
            // update_authoring refits the BVH *before* replacing the active
            // instances. The old raster remains stock until this revision is ready.
            let allowed = descriptor
                .filter(|d| d.revision == page.revision && page.preparation.ready())
                .and_then(|d| envelope(d.bounds));
            let root = page.draws.root;
            let mut any = false;
            for &(entity, _, _) in &page.draws.assets[range] {
                let Ok((bounds, transform, fixed, instances, owner)) = draws.get(entity) else {
                    continue;
                };
                let eligible = fixed
                    && instances
                    && transform.is_some_and(|t| t.affine() == Affine3A::IDENTITY)
                    && bounds
                        .zip(allowed)
                        .is_some_and(|(b, limit)| contains(limit, b));
                if eligible {
                    any = true;
                    if owner.is_none_or(|o| o.0 != root) {
                        commands.entity(entity).insert(ShadowCasterPage(root));
                    }
                } else if owner.is_some_and(|o| o.0 == root) {
                    commands.entity(entity).remove::<ShadowCasterPage>();
                }
            }
            if any {
                pages.spatial.roots.insert(id, root);
                if previous != Some(root) {
                    commands.entity(root).insert(ShadowPageDomain(room.root));
                }
            } else if previous == Some(root) {
                commands.entity(root).remove::<ShadowPageDomain>();
            }
        }
        pages.spatial.generation = pages
            .spatial
            .generation
            .checked_add(1)
            .expect("shadow spatial generation exhausted");
        commands
            .entity(room.root)
            .insert(ShadowSpatialGeneration(pages.spatial.generation));
    }
}

impl PageRoom {
    fn directional_cut(&self, frusta: &[Frustum]) -> Vec<(Entity, u8)> {
        let mut selected = Vec::new();
        let mask = ((1u16 << frusta.len()) - 1) as u8;
        self.index.visit_lanes(
            mask,
            |bounds, mask| lanes(bounds, mask, frusta),
            |i| self.source.descriptor(i).bounds,
            |i, mask| {
                if let Some(&page) = self.spatial.roots.get(&self.source.descriptor(i).id) {
                    selected.push((page, mask));
                }
                true
            },
        );
        selected
    }
}

fn publish(
    stream: Res<Stream>,
    transforms: Query<&GlobalTransform>,
    lights: Query<(Entity, &DirectionalLight, &CascadesFrusta)>,
    mut cuts: ResMut<ShadowCasterCuts>,
) {
    for room in stream.resident.values() {
        let Some(pages) = room.pages.as_ref() else {
            continue;
        };
        if pages.spatial.roots.is_empty()
            || !transforms
                .get(room.root)
                .is_ok_and(|t| t.affine() == Affine3A::IDENTITY)
        {
            continue;
        }
        for (light, sun, cascades) in &lights {
            if !sun.shadow_maps_enabled {
                continue;
            }
            for (&camera, frusta) in &cascades.frusta {
                if !(1..=8).contains(&frusta.len()) {
                    continue;
                }
                cuts.publish_directional(
                    DirectionalShadowView { camera, light },
                    frusta,
                    room.root,
                    pages.spatial.generation,
                    pages.directional_cut(frusta),
                );
            }
        }
    }
}

fn trace_work(
    lights: Query<(Entity, &CascadesFrusta)>,
    stats: Res<DirectionalShadowCandidateScopes>,
) {
    for (light, cascades) in &lights {
        for &camera in cascades.frusta.keys() {
            if let Some(work) = stats.stats(DirectionalShadowView { camera, light }) {
                debug!(
                    ?camera,
                    ?light,
                    hit_pages = work.spatial_hit_pages,
                    fallback_pages = work.spatial_fallback_pages,
                    member_visits = work.spatial_member_visits,
                    stock_visits = work.stock_visits,
                    frustum_tests = work.frustum_tests,
                    "directional page caster work"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{
        placement_page_tests::{cooked_viewer_placements, until},
        placement_pages::publish_test_page,
    };
    use bevy::{
        camera::visibility::{
            CascadesVisibleEntities, InheritedVisibility, NoFrustumCulling, ViewVisibility,
        },
        ecs::system::RunSystemOnce,
        light::check_dir_light_mesh_visibility,
        shape::{HalfSpace, ViewFrustum},
        transform::{TransformPlugin, TransformSystems},
    };
    use mundus_world::{Placement, Pose};

    fn frustum(x: f32) -> Frustum {
        Frustum(ViewFrustum {
            half_spaces: [
                Vec4::new(1., 0., 0., 4. - x),
                Vec4::new(-1., 0., 0., 4. + x),
                Vec4::new(0., 1., 0., 4.),
                Vec4::new(0., -1., 0., 4.),
                Vec4::new(0., 0., -1., -5.),
                Vec4::new(0., 0., 1., 100.),
            ]
            .map(HalfSpace::new),
        })
    }

    #[test]
    fn rejected_subtrees_skip_descriptor_reads_and_preserve_the_remaining_cascade() {
        use std::cell::RefCell;

        let box_at = |i: usize| {
            let x = i as f32 * 100.;
            Bounds {
                min: [x - 1., 0., 0.],
                max: [x + 1., 2., 2.],
            }
        };
        let index = super::super::coverage::Index::new(32, box_at);
        let frusta = [frustum(100.), frustum(3100.)];
        let reads = RefCell::new(Vec::new());
        let mut hits = Vec::new();
        index.visit_lanes(
            3,
            |bounds, mask| lanes(bounds, mask, &frusta),
            |i| {
                reads.borrow_mut().push(i);
                box_at(i)
            },
            |i, mask| {
                hits.push((i, mask));
                true
            },
        );
        assert_eq!(hits, [(1, 1), (31, 2)]);
        assert!(reads.borrow().iter().all(|i| !(8..24).contains(i)));
    }

    #[test]
    fn cooked_rigid_pages_match_stock_for_main_and_reflected_cascades() {
        let (_fixture, mut app, space) =
            cooked_viewer_placements("sculpture-east", None, |_, template| {
                [100., 101., 600., 601., 1100., 1101.]
                    .into_iter()
                    .enumerate()
                    .map(|(i, x)| Placement {
                        id: format!("shadow-sculpture-{i}"),
                        pose: Pose {
                            translation: [x, 1., 3.],
                            ..Pose::IDENTITY
                        },
                        ..template.clone()
                    })
                    .collect()
            });
        app.add_plugins((bevy::app::TaskPoolPlugin::default(), TransformPlugin))
            .init_resource::<ShadowCasterCuts>()
            .init_resource::<DirectionalShadowCandidateScopes>();
        app.world_mut().resource_mut::<Stream>().static_mesh_batch = true;
        until(&mut app, |w| {
            w.resource::<Stream>()
                .placement_page_source(&space)
                .is_some()
        });
        let ids: Vec<_> = app
            .world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .unwrap()
            .1
            .pages()
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids.len(), 3);
        for &id in &ids {
            assert!(publish_test_page(app.world_mut(), &space, id, 8));
        }
        let (room, entities) = {
            let mut stream = app.world_mut().resource_mut::<Stream>();
            stream.mark_test_view_ready(&space);
            let room = stream.resident.get_mut(&space).unwrap();
            let pages = room.pages.as_mut().unwrap();
            let ents = ids
                .iter()
                .map(|id| {
                    let p = pages.resident.get_mut(id).unwrap();
                    p.preparation = room.preparation;
                    assert_eq!(p.draws.static_draws.counts, [2]);
                    p.draws.assets[p.draws.static_draws.start].0
                })
                .collect::<Vec<_>>();
            (room.root, ents)
        };
        app.world_mut().run_schedule(PostUpdate);
        for &e in &entities {
            app.world_mut()
                .entity_mut(e)
                // Supply the mesh binding and inherited visibility normally
                // published by extraction/readiness for these real group AABBs.
                .insert((Mesh3d::default(), InheritedVisibility::VISIBLE))
                .remove::<NoFrustumCulling>();
        }
        let eye = app.world_mut().spawn_empty().id();
        let mirror = app.world_mut().spawn_empty().id();
        let layers = app
            .world()
            .get::<bevy::camera::visibility::RenderLayers>(entities[0])
            .unwrap()
            .clone();
        let sun = app
            .world_mut()
            .spawn((
                DirectionalLight {
                    shadow_maps_enabled: true,
                    ..default()
                },
                CascadesFrusta {
                    frusta: [
                        (
                            eye,
                            vec![frustum(100.), frustum(600.), frustum(100.), frustum(600.)],
                        ),
                        (mirror, vec![frustum(600.); 4]),
                    ]
                    .into_iter()
                    .collect(),
                },
                ViewVisibility::VISIBLE,
                layers,
            ))
            .id();
        let lists = |w: &World| {
            [eye, mirror].map(|cam| {
                w.get::<CascadesVisibleEntities>(sun).unwrap().entities[&cam]
                    .iter()
                    .map(|list| {
                        let mut entities = list.entities.clone();
                        entities.sort_unstable();
                        entities
                    })
                    .collect::<Vec<_>>()
            })
        };
        app.world_mut()
            .run_system_once(check_dir_light_mesh_visibility)
            .unwrap();
        let stock = lists(app.world());
        assert!(stock[0][0].contains(&entities[0]) && stock[1][0].contains(&entities[1]));
        assert!(!frustum(100.).intersects_obb(
            app.world().get::<Aabb>(entities[0]).unwrap(),
            &Affine3A::IDENTITY,
            true,
            true
        ));
        app.configure_sets(
            PostUpdate,
            PrepareShadowCasterCuts
                .after(TransformSystems::Propagate)
                .before(SimulationLightSystems::CheckLightVisibility),
        );
        install(&mut app);
        app.add_systems(
            PostUpdate,
            check_dir_light_mesh_visibility.in_set(SimulationLightSystems::CheckLightVisibility),
        );
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(lists(app.world()), stock);
        assert!(
            entities
                .iter()
                .all(|&e| app.world().get::<ShadowCasterPage>(e).is_some())
        );
        let stats = app.world().resource::<DirectionalShadowCandidateScopes>();
        for (camera, hits) in [(eye, 2), (mirror, 1)] {
            let s = stats
                .stats(DirectionalShadowView { camera, light: sun })
                .unwrap();
            assert_eq!(
                (
                    s.spatial_hit_pages,
                    s.spatial_member_visits,
                    s.spatial_fallback_pages
                ),
                (hits, hits, 0)
            );
        }
        let generation = app.world().get::<ShadowSpatialGeneration>(room).unwrap().0;
        app.world_mut().run_schedule(PostUpdate);
        assert_eq!(
            app.world().get::<ShadowSpatialGeneration>(room).unwrap().0,
            generation
        );
    }
}
