//! Complete fixed-sun authored depth, selected before stock C3 queueing.

use super::Upload;
use crate::{
    config::{CookedShadowReceiver, CookedShadowUpload},
    geometry::MeshStream,
    render::shadow_lod::{
        tile_coverage::{ReceiverFootprint, WorldBounds},
        tile_payload::CasterAlpha,
        tile_producer::PackedTileProducer,
        tile_receiver::ReceiverTable,
        tile_restore::{
            C2AtlasDemand, C2Restore, Restore, RestoreOwnerExtract, RestoredAtlasKey,
            RestoredCasterSource, early_receiver_buffer_bytes,
        },
        tile_upload::CasterArena,
    },
    stream::{CertifiedPackedShadowDraw, PackedShadowProofBudget, Stream},
    texture::{ShadowTailRetention, TextureStream},
};
use bevy::{
    app::SubApp,
    camera::visibility::{NoFrustumCulling, RenderLayers},
    ecs::{system::SystemParam, world::EntityRef},
    pbr::{
        CoveredShadowCasters, ExtractedDirectionalLight, LightEntity, PlanarWaterCapture,
        PlanarWaterReceiver, ShadowOverlayView, StaticShadowDepthGeneration, StaticShadowSeed,
        ViewLightEntities, linked_planar_shadow_camera, withdraw_static_shadow_depth,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, MainWorld, Render, RenderStartup, RenderSystems,
        camera::ExtractedCamera,
        render_resource::{
            BindGroup, Buffer, BufferDescriptor, BufferUsages, RenderPipeline, TextureId,
            TextureView,
        },
        renderer::{RenderDevice, RenderQueue},
        sync_world::MainEntity,
        view::ExtractedView,
    },
};
use mundus_world::{BaseAlpha, PlacementPageId, PlacementPages};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
    mem::size_of,
    num::{NonZeroU32, NonZeroU64},
    sync::Arc,
    time::{Duration, Instant},
};

#[path = "tile_runtime_authority.rs"]
mod authority;
#[path = "tile_runtime_early_c2.rs"]
mod c2;
#[path = "tile_runtime_selected.rs"]
mod selected;
pub(super) use selected::install_selected;

use authority::{Authority, ProofFailure, Writer, Writers};

pub(super) fn install(
    render: &mut SubApp,
    settings: CookedShadowUpload,
    policy: CookedShadowReceiver,
    restored: bool,
) {
    render
        .insert_resource(Early {
            settings,
            policy,
            pipeline: None,
            resolve: [None, None],
            c2_resolve: [None, None],
            source: None,
            room_layers: RenderLayers::none(),
            membership: Membership::default(),
            membership_current: false,
            authority: Authority::default(),
            writers: Writers::default(),
            casters: Arc::default(),
            waiting_draws: BTreeSet::new(),
            waiting_materials: BTreeSet::new(),
            stock_wait: None,
            member_wait: None,
            asset_wait: None,
            last_result: None,
            restored_submission: 0,
            restored_reader: None,
            c2_reader: None,
            c2_last_result: [None, None],
        })
        .add_systems(RenderStartup, prepare_pipeline)
        .add_systems(
            Render,
            choose
                .in_set(RenderSystems::PrepareViews)
                .after(C2AtlasDemand),
        );
    let certificate = (authority::check, collect).chain();
    if restored {
        render.add_systems(ExtractSchedule, certificate.after(RestoreOwnerExtract));
        render.add_systems(
            Render,
            acknowledge_restored
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );
    } else {
        render.add_systems(ExtractSchedule, certificate.after(super::extract));
    }
}

pub(super) fn install_shadow_tail_requests(render: &mut SubApp) {
    render.add_systems(ExtractSchedule, request_shadow_tails.after(collect));
}

fn request_shadow_tails(restore: Res<Restore>, early: Res<Early>, mut main: ResMut<MainWorld>) {
    let Some(bytes) = restore.shadow_tail_retention_bytes() else {
        return;
    };
    let request = restore.proof_source().and_then(|proof| {
        let placements = proof.placements;
        (early.authority.current(placements, proof.room) && early.asset_wait.is_none()).then(|| {
            ShadowTailRetention {
                bytes,
                slots: proof.caster.alpha_slots.clone(),
                placements: placements.clone(),
                room: proof.room,
                sun: proof.sun,
            }
        })
    });
    main.resource_mut::<TextureStream>().shadow_tail_retention = request;
}

#[derive(Resource)]
struct Early {
    settings: CookedShadowUpload,
    policy: CookedShadowReceiver,
    pipeline: Option<RenderPipeline>,
    resolve: [Option<Resolve>; 2],
    c2_resolve: [Option<Resolve>; 2],
    source: Option<(SourceGeneration, Entity)>,
    room_layers: RenderLayers,
    membership: Membership,
    membership_current: bool,
    authority: Authority,
    writers: Writers,
    casters: Arc<CoveredShadowCasters>,
    waiting_draws: BTreeSet<Entity>,
    waiting_materials: BTreeSet<AssetId<StandardMaterial>>,
    stock_wait: Option<&'static str>,
    member_wait: Option<&'static str>,
    asset_wait: Option<&'static str>,
    last_result: Option<Result<C3Recipients, &'static str>>,
    restored_submission: u64,
    restored_reader: Option<(RestoredAtlasKey, u64)>,
    c2_reader: Option<(RestoredAtlasKey, u64)>,
    c2_last_result: [Option<Result<(), &'static str>>; 2],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceGeneration {
    Live(u64),
    Restored(TextureId),
}

#[derive(Clone, Copy)]
enum AuthoredAssets<'a> {
    Live(&'a CasterArena),
    Restored(&'a RestoredCasterSource),
}

struct WriterSource<'a> {
    placements: &'a Arc<PlacementPages>,
    room: Entity,
    eye: Option<Entity>,
    generation: Option<SourceGeneration>,
    assets: Option<AuthoredAssets<'a>>,
}

#[derive(SystemParam)]
struct SourceInputs<'w> {
    live: Option<Res<'w, Upload>>,
    restored: Option<Res<'w, Restore>>,
}

impl SourceInputs<'_> {
    fn writer_source(&self) -> Option<WriterSource<'_>> {
        if let Some(upload) = self.live.as_ref().filter(|u| !u.selected) {
            let scene = upload.wanted.as_ref()?;
            let arena = upload.resident.as_ref().filter(|arena| {
                arena.selected.is_none()
                    && Arc::ptr_eq(arena.source.placements(), &scene.placements)
            });
            return Some(WriterSource {
                placements: &scene.placements,
                room: scene.room,
                eye: upload.eye,
                generation: arena
                    .and(upload.producer.as_ref())
                    .map(|producer| SourceGeneration::Live(producer.identity().0)),
                assets: arena.map(AuthoredAssets::Live),
            });
        }
        let proof = self.restored.as_ref()?.proof_source()?;
        Some(WriterSource {
            placements: proof.placements,
            room: proof.room,
            eye: Some(proof.eye),
            generation: Some(SourceGeneration::Restored(proof.texture)),
            assets: Some(AuthoredAssets::Restored(proof.caster)),
        })
    }
}

#[derive(Default)]
struct Membership {
    revision: Option<u64>,
    pages: BTreeMap<PlacementPageId, Page>,
    work: VecDeque<PlacementPageId>,
    poses: u64,
    started: Option<Instant>,
}

struct Page {
    id: PlacementPageId,
    root: Entity,
    next: usize,
    waiting: VecDeque<usize>,
    admitted: Vec<Entity>,
    poses: u64,
}

impl Membership {
    fn update_pages(
        &mut self,
        revision: u64,
        resident_root: impl Fn(PlacementPageId) -> Option<Entity>,
        resident_roots: impl Iterator<Item = (PlacementPageId, Entity)>,
        writers: &mut Writers,
        casters: &mut Arc<CoveredShadowCasters>,
    ) {
        if self.revision == Some(revision) {
            return;
        }
        self.pages.retain(|&id, page| {
            if resident_root(id) == Some(page.root) {
                return true;
            }
            writers.pages.remove(&page.root);
            for &entity in &page.admitted {
                writers.remove(entity);
                Arc::make_mut(casters).remove(&MainEntity::from(entity));
            }
            self.poses -= page.poses;
            false
        });
        self.work.retain(|id| self.pages.contains_key(id));
        for (id, root) in resident_roots {
            if let Entry::Vacant(entry) = self.pages.entry(id) {
                entry.insert(Page {
                    id,
                    root,
                    next: 0,
                    waiting: VecDeque::new(),
                    admitted: Vec::new(),
                    poses: 0,
                });
                self.work.push_back(id);
                writers.pages.insert(root, id);
            }
        }
        self.revision = Some(revision);
        if !self.work.is_empty() {
            self.started.get_or_insert_with(Instant::now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_mirror_can_resolve_after_a_primary_coverage_miss() {
        let camera = World::new().spawn_empty().id();
        for primary in [None, Some(false)] {
            let resolve = |_: usize, covered: bool| covered.then_some(());
            assert_eq!(
                resolve_c3_views(true, primary, Some((camera, true)), resolve),
                (None, Some((camera, ())))
            );
            assert_eq!(
                resolve_c3_views(false, primary, Some((camera, true)), resolve),
                (None, None)
            );
        }
        let mut remaining = 1usize;
        let result = resolve_c3_views(true, Some(()), Some((camera, ())), |_, ()| {
            remaining = remaining.checked_sub(1)?;
            Some(())
        });
        assert_eq!(result, (Some(()), None));
    }

    #[test]
    fn page_owner_delta_preserves_other_current_writers_and_view_revisions() {
        let mut world = World::new();
        let stable_root = world.spawn_empty().id();
        let first_root = world.spawn_empty().id();
        let second_root = world.spawn_empty().id();
        let stable_draw = world.spawn_empty().id();
        let first_draw = world.spawn_empty().id();
        let stable = PlacementPageId {
            cell: [1, 2],
            shard: 0,
        };
        let replaced = PlacementPageId {
            cell: [3, 4],
            shard: 0,
        };
        let mut membership = Membership::default();
        let mut writers = Writers::default();
        let mut casters = Arc::new(CoveredShadowCasters::default());
        let update = |revision,
                      new_root,
                      membership: &mut Membership,
                      writers: &mut Writers,
                      casters: &mut Arc<CoveredShadowCasters>| {
            let roots = BTreeMap::from([(stable, stable_root), (replaced, new_root)]);
            membership.update_pages(
                revision,
                |id| roots.get(&id).copied(),
                roots.iter().map(|(&id, &root)| (id, root)),
                writers,
                casters,
            );
        };
        update(1, first_root, &mut membership, &mut writers, &mut casters);
        for (id, draw) in [(stable, stable_draw), (replaced, first_draw)] {
            let page = membership.pages.get_mut(&id).unwrap();
            page.admitted.push(draw);
            page.next = 1;
            page.poses = 1;
            Arc::make_mut(&mut casters).insert(draw.into(), Entity::PLACEHOLDER);
        }
        membership.poses = 2;
        membership.work.clear();
        let previous_submission = casters.clone();
        update(2, first_root, &mut membership, &mut writers, &mut casters);
        assert!(Arc::ptr_eq(&previous_submission, &casters));
        assert!(membership.work.is_empty());

        update(3, second_root, &mut membership, &mut writers, &mut casters);
        assert_eq!(membership.work.pop_front(), Some(replaced));
        assert!(membership.work.is_empty());
        assert_eq!(membership.pages[&stable].admitted, [stable_draw]);
        assert_eq!(membership.pages[&replaced].next, 0);
        assert!(casters.contains_key(&MainEntity::from(stable_draw)));
        assert!(!casters.contains_key(&MainEntity::from(first_draw)));
        assert!(previous_submission.contains_key(&MainEntity::from(first_draw)));
        assert_eq!(membership.poses, 1);
        assert!(!writers.pages.contains_key(&first_root));
        assert_eq!(writers.pages.get(&second_root), Some(&replaced));
    }
}

fn collect(
    stream: Extract<Res<Stream>>,
    geometry: Extract<Res<MeshStream>>,
    entities: Extract<Query<EntityRef>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    textures: Extract<Option<Res<TextureStream>>>,
    certificate_budget: Extract<Res<PackedShadowProofBudget>>,
    sources: SourceInputs,
    independent: Option<Res<bevy::pbr::StaticShadowCasterScales>>,
    mut early: ResMut<Early>,
) {
    early.membership_current = false;
    if sources.restored.is_some() {
        early.restored_submission = early
            .restored_submission
            .checked_add(1)
            .expect("restored shadow submission serial");
    }
    let inputs = (|| {
        let source = sources.writer_source()?;
        if !early.authority.current(source.placements, source.room) {
            return None;
        }
        let eye = source.eye?;
        let generation = source.generation?;
        let space = &source.placements.space().id;
        let pages = stream.cooked_shadow_pages(space, source.room, source.placements, eye)?;
        Some((
            source.assets?,
            source.room,
            generation,
            stream.layers(space),
            pages,
        ))
    })();
    let Some((assets, room, generation, layers, resident)) = inputs else {
        early.member_wait = Some("current packed room or shadow view is pending");
        return;
    };
    if early.source != Some((generation, room)) {
        early.source = Some((generation, room));
        early.room_layers = layers;
        early.membership = Membership::default();
        early.writers = Writers::default();
        early.casters = Arc::default();
    }
    if independent.is_some() {
        early.writers.bound.get_or_insert_with(Default::default);
    }
    if !entities
        .get(room)
        .is_ok_and(|root| authority::root_current(root, None))
    {
        early
            .authority
            .revoke("authored room root moved or was hidden");
        return;
    }
    if early.asset_wait.is_some() {
        return;
    }

    let budget = Duration::from_micros(u64::from(early.policy.membership_budget_us.get()));
    let start = Instant::now();
    let layers = early.room_layers.clone();
    let published_packet_bytes = match assets {
        AuthoredAssets::Live(arena) => arena.packet_bytes(),
        AuthoredAssets::Restored(_) => 0,
    };
    let available = u64::from(early.settings.packet_bytes.get())
        .saturating_sub(published_packet_bytes)
        .saturating_sub(certificate_budget.used_bytes());
    let early = &mut *early;
    let membership = &mut early.membership;
    let writers = &mut early.writers;
    let casters = &mut early.casters;
    membership.update_pages(
        resident.revision(),
        |id| resident.resident_root(id),
        resident.resident_roots(),
        writers,
        casters,
    );

    // The only full writer registry owns the published map. Budget for the
    // old immutable queue map during a real page/draw delta as well.
    let per_group = (3
        * (size_of::<Writer>()
            + size_of::<MainEntity>()
            + 3 * size_of::<Entity>()
            + if independent.is_some() {
                2 * size_of::<(Entity, usize, AssetId<Mesh>)>()
            } else {
                0
            })) as u64;
    let per_page = (3 * (size_of::<Page>() + size_of::<PlacementPageId>())) as u64;
    let limit = available.saturating_sub(per_page.saturating_mul(membership.pages.len() as u64))
        / per_group;
    if writers.draws.len() as u64 > limit {
        early.member_wait = Some("current authored writer proof exceeds its packet allowance");
        return;
    }
    let current_image = |slot| textures.as_ref()?.confirmed_tail(slot).map(|(id, _, _)| id);
    let image_may_be_pending = |slot, id| {
        textures.as_ref().is_none_or(|textures| {
            textures.confirmed_tail(slot).is_none()
                || textures.active_images(slot).contains(&Some(id))
        })
    };
    let mut waiting = None;
    // A page gets one budgeted turn. A pending draw cannot starve other pages
    // or be retried repeatedly in the same frame.
    for _ in 0..membership.work.len() {
        if start.elapsed() >= budget {
            break;
        }
        let id = membership
            .work
            .pop_front()
            .expect("unfinished authored page");
        let page = membership
            .pages
            .get_mut(&id)
            .expect("current authored page");
        let Some((owner, count)) = resident.ready_page(id).and_then(|owner| {
            let count = owner.certified_draw_count()?;
            Some((owner, count))
        }) else {
            membership.work.push_back(id);
            waiting.get_or_insert("packed page's current draw certificate is pending");
            continue;
        };
        if !entities
            .get(page.root)
            .is_ok_and(|root| authority::root_current(root, Some(room)))
        {
            early
                .authority
                .revoke("authored page root moved or was hidden");
            return;
        }
        let mut retries = page.waiting.len();
        while start.elapsed() < budget {
            if writers.draws.len() as u64 >= limit {
                waiting.get_or_insert("current authored writer proof exceeds its packet allowance");
                break;
            }
            let ordinal = if page.next < count {
                let ordinal = page.next;
                page.next += 1;
                ordinal
            } else if retries > 0 {
                retries -= 1;
                page.waiting
                    .pop_front()
                    .expect("retrying an unfinished authored draw")
            } else {
                break;
            };
            let Some(draw) = owner.certified_draw(ordinal) else {
                early
                    .authority
                    .revoke("current page certificate lost a published draw");
                return;
            };
            let main = draw.entity;
            let (writer, alpha, members, actual) = match page.verify(
                ordinal,
                draw,
                &geometry,
                &entities,
                &layers,
                &materials,
                current_image,
                image_may_be_pending,
            ) {
                Ok(accepted) => accepted,
                Err(ProofFailure::Pending(reason)) => {
                    page.waiting.push_back(ordinal);
                    if early.member_wait != Some(reason) && waiting.is_none() {
                        info!(
                            ?id,
                            ordinal,
                            ?main,
                            reason,
                            "published authored C3 writer awaiting current ownership"
                        );
                    }
                    waiting.get_or_insert(reason);
                    continue;
                }
                Err(ProofFailure::Changed(reason)) => {
                    warn!(
                        ?id,
                        ordinal,
                        ?main,
                        reason,
                        "published authored C3 writer changed"
                    );
                    early.authority.revoke(reason);
                    return;
                }
            };
            let render = writer.render;
            if let Some(bound) = &mut writers.bound {
                bound.update(main, writer.slot, actual);
            }
            if !writers.admit(main, writer, alpha)
                || Arc::make_mut(casters).insert(main.into(), render).is_some()
            {
                early
                    .authority
                    .revoke("a certified writer belongs to multiple packed groups");
                return;
            }
            page.poses += u64::from(members);
            membership.poses += u64::from(members);
            page.admitted.push(main);
        }
        if page.next < count || !page.waiting.is_empty() {
            membership.work.push_back(id);
        }
    }
    if !membership.work.is_empty() {
        early.member_wait = waiting.or(Some("current authored placement pages are still pending"));
        return;
    }
    if casters.is_empty() {
        early.member_wait = Some("verified source has no current authored caster");
        return;
    }
    if let Some(started) = membership.started.take() {
        info!(
            ?generation,
            revision = resident.revision(),
            groups = casters.len(),
            poses = membership.poses,
            pages = membership.pages.len(),
            certificate_bytes = certificate_budget.used_bytes(),
            membership_wall_us = started.elapsed().as_micros() as u64,
            "complete authored C3 current placement membership"
        );
    }
    early.member_wait = None;
    early.membership_current = true;
}

impl Page {
    fn verify(
        &self,
        ordinal: usize,
        draw: CertifiedPackedShadowDraw<'_>,
        geometry: &MeshStream,
        entities: &Query<EntityRef>,
        layers: &RenderLayers,
        materials: &Assets<StandardMaterial>,
        current_image: impl FnOnce(usize) -> Option<AssetId<Image>>,
        image_may_be_pending: impl FnOnce(usize, AssetId<Image>) -> bool,
    ) -> Result<(Writer, CasterAlpha, u32, AssetId<Mesh>), ProofFailure> {
        use ProofFailure::{Changed, Pending};
        let recipe = draw.writer;
        let alpha = match recipe.alpha {
            BaseAlpha::Opaque {} => CasterAlpha::Opaque,
            BaseAlpha::Mask { cutoff } => CasterAlpha::Mask {
                cutoff: cutoff.to_bits(),
                texture: recipe.texture,
            },
            BaseAlpha::Blend { .. } => {
                return Err(Changed("published writer is a blended material"));
            }
        };
        let entity = entities
            .get(draw.entity)
            .map_err(|_| Changed("live published writer entity does not exist"))?;

        authority::validate_material(
            alpha,
            materials.get(draw.material),
            current_image,
            image_may_be_pending,
        )?;
        // Stock removes this temporary flag when it publishes the ready page.
        if entity.contains::<NoFrustumCulling>() {
            return Err(Pending("writer is still leaving placement preparation"));
        }
        let writer = Writer {
            page: self.id,
            draw: ordinal,
            parent: self.root,
            material: draw.material,
            slot: recipe.slot,
            render: authority::phase_render_entity(entity),
            pose: recipe.pose,
            instances: recipe.instances.clone(),
            group_bounds: recipe.group_bounds,
        };
        writer.validate(entity, layers, draw.mesh, |mesh| {
            authority::authored_mesh(geometry, recipe.slot, mesh)
        })?;
        let actual = entity
            .get::<Mesh3d>()
            .ok_or(Pending("writer mesh pending"))?
            .id();
        Ok((writer, alpha, recipe.members, actual))
    }
}

// Whole-source atlases store the full authored geometry. Current membership
// certifies neither a different tier nor a different fallback. Check distinct
// bound sources, never the complete caster roster, separately for each view.
fn whole_geometry_current(world: &World, early: &Early, view: &ShadowOverlayView) -> bool {
    let Some(candidates) = world.get_resource::<super::super::Candidates>() else {
        return true;
    };
    if !candidates.policy.check_cooked_source_geometry() {
        return true;
    }
    let Some(bound) = &early.writers.bound else {
        return false;
    };
    if bound.len() != early.casters.len() {
        return false;
    }
    let choices = world.resource::<bevy::pbr::StaticMeshShadowLods>();
    let meshes = world.resource();
    let allocator = world.resource();
    bound.sources.keys().all(|&(slot, source)| {
        let Some(asset) = candidates.resident.iter().find(|a| a.slot == Some(slot)) else {
            return true;
        };
        bevy::pbr::StaticMeshShadowLods::resident_geometry_ready(source, meshes, allocator)
            && asset
                .levels
                .iter()
                .any(|&(level, id, _)| level == 0 && id == source)
            && choices.current_candidate(view.view, view.frame, source) == Some(source)
    })
}

fn choose(world: &mut World) {
    if !withdraw_static_shadow_depth(world) {
        return;
    }
    let selected_start = world
        .contains_resource::<selected::Selected>()
        .then(Instant::now);
    let outcome = world.resource_scope(|world, mut early: Mut<Early>| {
        if world.get_resource::<Upload>().is_some_and(|u| !u.selected) {
            world.resource_scope(|world, mut upload: Mut<Upload>| {
                prepare(world, &mut early, DepthSource::Live(&mut upload))
            })
        } else if world.contains_resource::<Restore>() {
            world.resource_scope(|world, mut restore: Mut<Restore>| {
                prepare(world, &mut early, DepthSource::Restored(&mut restore))
            })
        } else {
            Err("whole-source atlas is disabled")
        }
    });
    let selected = selected_start.map(|started| selected::offer(world, started));
    let result = c2::offer(world, outcome, selected);
    let mut early = world.resource_mut::<Early>();
    if early.last_result != Some(result) {
        match result {
            Ok(C3Recipients {
                primary: true,
                mirror,
            }) => info!(
                mirror,
                "selected approximate complete authored C3 depth before queue"
            ),
            Ok(_) => {
                info!("selected restored mirror C3 depth before queue; primary retained stock")
            }
            Err(reason) => info!(reason, "complete authored C3 retained stock before queue"),
        }
        early.last_result = Some(result);
    }
}

fn acknowledge_restored(
    mut early: ResMut<Early>,
    mut restore: ResMut<Restore>,
    mut c2: Option<ResMut<C2Restore>>,
) {
    if let Some((key, submission)) = early.restored_reader.take() {
        restore.acknowledge_reader(key, submission);
    }
    if let Some((key, submission)) = early.c2_reader.take()
        && let Some(c2) = c2.as_mut()
    {
        c2.0.acknowledge_reader(key, submission);
    }
}

fn camera(world: &mut World, owner: Entity) -> Option<Entity> {
    let mut cameras = world.query_filtered::<(Entity, &ExtractedView), With<ExtractedCamera>>();
    let mut matching = cameras.iter(world).filter_map(|(entity, view)| {
        let retained = view.retained_view_entity;
        (retained.main_entity.id() == owner
            && retained.auxiliary_entity.is_none()
            && retained.subview_index == 0)
            .then_some(entity)
    });
    let camera = matching.next()?;
    matching.next().is_none().then_some(camera)
}

fn c3(
    world: &World,
    camera: Entity,
    sun: Entity,
    layers: &RenderLayers,
) -> Option<ShadowOverlayView> {
    cascade(world, camera, sun, layers, 3)
}

fn cascade(
    world: &World,
    camera: Entity,
    sun: Entity,
    layers: &RenderLayers,
    index: u32,
) -> Option<ShadowOverlayView> {
    let lights = world.get::<ViewLightEntities>(camera)?;
    let eye = world
        .get::<ExtractedView>(camera)?
        .retained_view_entity
        .main_entity;
    let mut matching = lights.lights.iter().filter_map(|&entity| {
        let view = ShadowOverlayView::current(world, entity)?;
        (view.retained.main_entity.id() == sun
            && view.retained.auxiliary_entity == Some(eye)
            && view.retained.subview_index == index
            && world
                .get::<RenderLayers>(entity)
                .is_some_and(|live| live.intersects(layers)))
        .then_some(view)
    });
    let view = matching.next()?;
    matching.next().is_none().then_some(view)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct C3Recipients {
    primary: bool,
    mirror: bool,
}

struct Offer {
    generation: StaticShadowDepthGeneration,
    camera: Entity,
    views: C3Views,
}
enum C3Views {
    Live {
        main: StaticShadowSeed,
        mirror: Option<(Entity, StaticShadowSeed)>,
    },
    Restored {
        main: Option<StaticShadowSeed>,
        mirror: Option<(Entity, StaticShadowSeed)>,
    },
}

enum DepthSource<'a> {
    Live(&'a mut Upload),
    Restored(&'a mut Restore),
}

enum DepthReceiver<'a> {
    Live {
        arena: &'a CasterArena,
        producer: &'a mut PackedTileProducer,
    },
    Restored {
        restore: &'a mut Restore,
        key: RestoredAtlasKey,
        light: &'a ExtractedDirectionalLight,
    },
}

impl DepthReceiver<'_> {
    fn table(
        &mut self,
        footprint: &ReceiverFootprint,
        submission: u64,
        byte_limit: usize,
    ) -> Option<(TextureView, ReceiverTable)> {
        match self {
            Self::Live { arena, producer } => {
                producer.receiver(footprint, arena, submission, byte_limit)
            }
            Self::Restored {
                restore,
                key,
                light,
            } => restore.receiver(*key, light, footprint, submission, byte_limit),
        }
    }
}

fn prepare(
    world: &mut World,
    early: &mut Early,
    source: DepthSource<'_>,
) -> Result<Offer, &'static str> {
    let (owner, sun, room, placements, expected) = match &source {
        DepthSource::Live(upload) => {
            let (Some(owner), Some(sun), Some(scene), Some(producer), Some(_)) = (
                upload.eye,
                upload.sun,
                upload.wanted.as_ref(),
                upload.producer.as_ref(),
                upload.resident.as_ref(),
            ) else {
                return Err("whole authored atlas producer or scene is pending");
            };
            (
                owner,
                sun,
                scene.room,
                &scene.placements,
                SourceGeneration::Live(producer.identity().0),
            )
        }
        DepthSource::Restored(restore) => {
            let proof = restore
                .proof_source()
                .ok_or("restored authored C3 atlas is not ready")?;
            (
                proof.eye,
                proof.sun,
                proof.room,
                proof.placements,
                SourceGeneration::Restored(proof.texture),
            )
        }
    };
    if !early.authority.current(placements, room) {
        return Err("whole authored writer source is no longer current");
    }
    if let Some(reason) = early.asset_wait {
        return Err(reason);
    }
    if !world
        .resource::<RenderDevice>()
        .features()
        .contains(wgpu::Features::DEPTH_CLIP_CONTROL)
    {
        return Err("complete source requires hardware directional unclipped depth");
    }
    if let DepthSource::Live(upload) = &source {
        if upload.projected_rays.is_none() || upload.current_rays != upload.projected_rays {
            return Err("authored sun differs from the rasterized atlas");
        }
        if !upload
            .producer
            .as_ref()
            .is_some_and(PackedTileProducer::complete)
        {
            return Err("whole authored atlas has unpublished tiles");
        }
    }
    if early.source != Some((expected, room)) {
        return Err("current authored placement membership does not own the atlas");
    }
    if let Some(reason) = early.member_wait {
        return Err(reason);
    }
    if let Some(reason) = early.stock_wait {
        return Err(reason);
    }
    if !early.membership_current {
        return Err("current authored placements have not been certified");
    }
    let covered = early.casters.clone();
    let camera = camera(world, owner).ok_or("current primary camera is unavailable")?;
    let restored = matches!(source, DepthSource::Restored(_));
    let primary = c3(world, camera, sun, &early.room_layers);
    if !restored && primary.is_none() {
        return Err("current primary C3 is unavailable");
    }
    let linked_camera = if restored {
        linked_planar_shadow_camera(world, camera)
    } else {
        world
            .get::<PlanarWaterReceiver>(camera)
            .map(|receiver| receiver.0)
            .and_then(|link| {
                let mirror = self::camera(world, link.mirror)?;
                (world.get::<PlanarWaterCapture>(mirror)?.0 == link).then_some(mirror)
            })
    };
    let mut mirror = linked_camera
        .and_then(|camera| Some((camera, c3(world, camera, sun, &early.room_layers)?)));
    if restored {
        mirror = mirror.filter(|(camera, view)| {
            world.get::<RenderLayers>(*camera) == Some(&early.room_layers)
                && world.get::<RenderLayers>(view.view).is_some_and(|layers| {
                    layers.intersection(&early.room_layers) == early.room_layers
                })
        });
    }
    let bounds = placements.space().bounds;
    let bounds = WorldBounds::new(bounds.min.map(f64::from), bounds.max.map(f64::from))
        .ok_or("cooked world bounds are invalid")?;
    let started = Instant::now();
    let (generation, grid, source_bytes, submission, mut receiver) = match source {
        DepthSource::Live(upload) => {
            let (Some(arena), Some(producer), Some(rays)) = (
                upload.resident.as_ref(),
                upload.producer.as_mut(),
                upload.projected_rays,
            ) else {
                return Err("whole authored atlas producer is pending");
            };
            let grid = arena
                .payloads
                .coverage()
                .grid()
                .ok_or("cooked light grid is unavailable")?
                .clone();
            let (revision, atlas) = producer.identity();
            let generation = StaticShadowDepthGeneration {
                revision: NonZeroU64::new(revision).ok_or("invalid atlas generation")?,
                atlas,
                rays,
            };
            (
                generation,
                grid,
                arena.body_bytes.saturating_add(producer.reserved_bytes()),
                upload.submission,
                DepthReceiver::Live { arena, producer },
            )
        }
        DepthSource::Restored(restore) => {
            let witness = primary
                .as_ref()
                .or_else(|| mirror.as_ref().map(|(_, v)| v))
                .ok_or("no current primary or reciprocal C3 shadow view")?;
            let Some(LightEntity::Directional { light_entity, .. }) =
                world.get::<LightEntity>(witness.view)
            else {
                return Err("restored C3 has no current physical sun");
            };
            let light = world
                .get::<ExtractedDirectionalLight>(*light_entity)
                .ok_or("restored C3 has no current extracted sun")?;
            mirror = mirror.filter(|(_, view)| {
                matches!(
                    world.get::<LightEntity>(view.view),
                    Some(LightEntity::Directional { light_entity: mirror_light, .. })
                        if mirror_light == light_entity
                )
            });
            let restored = restore
                .ready(owner, sun, light)
                .ok_or("restored C3 no longer matches the current sun and raster bias")?;
            let key = restored.key;
            if expected != SourceGeneration::Restored(key.texture) {
                return Err("restored C3 physical generation changed");
            }
            // Restore installs once. Its unmoving texture ID is the physical generation.
            let generation = StaticShadowDepthGeneration {
                revision: NonZeroU64::MIN,
                atlas: key.texture,
                rays: restored.identity.raster_sun_bits,
            };
            let submission = early.restored_submission;
            let grid = restored.grid.clone();
            let source_bytes = restored.atlas_bytes;
            (
                generation,
                grid,
                source_bytes,
                submission,
                DepthReceiver::Restored {
                    restore,
                    key,
                    light,
                },
            )
        }
    };
    let policy = early.policy;
    let resolve_bytes = early_receiver_buffer_bytes(policy.table_bytes.get());
    if source_bytes.saturating_add(resolve_bytes) > u64::from(early.settings.gpu_bytes.get()) {
        return Err("complete C3 resolve exceeds the arena byte ceiling");
    }
    let budget = Duration::from_micros(u64::from(policy.prepare_budget_us.get()));
    let pipeline = early
        .pipeline
        .as_ref()
        .ok_or("complete C3 resolve pipeline is unavailable")?;
    let mut requested = false;
    let mut seed = |view: ShadowOverlayView, resolve: &mut Option<Resolve>| {
        if started.elapsed() >= budget {
            return None;
        }
        let clip = Mat4::from_cols_array(&view.clip_from_world.map(f32::from_bits));
        let (footprint, inverse) = grid.stock_layer_footprint(clip, view.size, bounds)?;
        let tiles = NonZeroU32::new(u32::try_from(footprint.tiles().count()).ok()?)?;
        requested = true;
        let (depth, table) =
            receiver.table(&footprint, submission, policy.table_bytes.get() as usize)?;
        let inputs = resolve.as_mut()?.bind(
            world,
            pipeline,
            generation.atlas,
            &depth,
            table,
            inverse,
            view.size,
        );
        (started.elapsed() < budget).then(|| StaticShadowSeed {
            view,
            covered: covered.clone(),
            pipeline: pipeline.clone(),
            inputs,
            tiles,
        })
    };
    let (main, mirror) = resolve_c3_views(restored, primary, mirror, |slot, view| {
        seed(view, &mut early.resolve[slot])
    });
    if requested && let DepthReceiver::Restored { key, .. } = receiver {
        // A table attempt may have reserved readers even when the view falls back.
        early.restored_reader = Some((key, submission));
    }
    let views = if restored {
        if main.is_none() && mirror.is_none() {
            return Err("whole atlas did not cover either current C3 within budget");
        }
        C3Views::Restored { main, mirror }
    } else {
        C3Views::Live {
            main: main.ok_or("whole atlas did not cover the current primary C3 within budget")?,
            mirror,
        }
    };
    Ok(Offer {
        generation,
        camera,
        views,
    })
}

fn resolve_c3_views<V, S>(
    independent_mirror: bool,
    primary: Option<V>,
    mirror: Option<(Entity, V)>,
    mut resolve: impl FnMut(usize, V) -> Option<S>,
) -> (Option<S>, Option<(Entity, S)>) {
    let main = primary.and_then(|view| resolve(0, view));
    let mirror = mirror
        .filter(|_| independent_mirror || main.is_some())
        .and_then(|(camera, view)| Some((camera, resolve(1, view)?)));
    (main, mirror)
}

struct Resolve {
    table: Buffer,
    cascade: Buffer,
    previous_table: Option<ReceiverTable>,
    previous_cascade: [u8; 80],
    bind_group: Option<(bevy::render::render_resource::TextureId, BindGroup)>,
    issued_upload_bytes: Option<u64>,
}

impl Resolve {
    fn new(device: &RenderDevice, bytes: u64, measure: bool) -> Self {
        let create = |size, usage| {
            device.create_buffer(&BufferDescriptor {
                label: Some("complete authored C3 resolve"),
                size,
                usage: usage | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        Self {
            table: create(bytes, BufferUsages::STORAGE),
            cascade: create(80, BufferUsages::UNIFORM),
            previous_table: None,
            previous_cascade: [0; 80],
            bind_group: None,
            issued_upload_bytes: measure.then_some(0),
        }
    }

    fn take_upload_bytes(&mut self) -> u64 {
        self.issued_upload_bytes.as_mut().map_or(0, std::mem::take)
    }

    fn bind(
        &mut self,
        world: &World,
        pipeline: &RenderPipeline,
        atlas: bevy::render::render_resource::TextureId,
        depth: &TextureView,
        table: ReceiverTable,
        inverse: Mat4,
        size: [u32; 2],
    ) -> BindGroup {
        let mut uniform = [0; 80];
        for (word, value) in uniform.chunks_exact_mut(4).zip(inverse.to_cols_array()) {
            word.copy_from_slice(&value.to_le_bytes());
        }
        uniform[64..68].copy_from_slice(&size[0].to_le_bytes());
        uniform[68..72].copy_from_slice(&size[1].to_le_bytes());
        let queue = world.resource::<RenderQueue>();
        let mut uploaded = 0;
        if self.previous_cascade != uniform {
            queue.write_buffer(&self.cascade, 0, &uniform);
            uploaded += uniform.len() as u64;
            self.previous_cascade = uniform;
        }
        if self
            .previous_table
            .as_ref()
            .is_none_or(|last| last.bytes() != table.bytes())
        {
            queue.write_buffer(&self.table, 0, table.bytes());
            uploaded += table.bytes().len() as u64;
            self.previous_table = Some(table);
        }
        if let Some(bytes) = &mut self.issued_upload_bytes {
            *bytes = bytes.saturating_add(uploaded);
        }
        if let Some((current, group)) = &self.bind_group
            && *current == atlas
        {
            return group.clone();
        }
        let device = world.resource::<RenderDevice>();
        let layout = pipeline.get_bind_group_layout(0);
        let group: BindGroup = device
            .wgpu_device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("complete authored C3 resolve"),
                layout: &layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.cascade.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.table.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(depth),
                    },
                ],
            })
            .into();
        self.bind_group = Some((atlas, group.clone()));
        group
    }
}

fn prepare_pipeline(
    device: Res<RenderDevice>,
    mut early: ResMut<Early>,
    companion: Option<Res<C2Restore>>,
) {
    let bytes = u64::from(early.policy.table_bytes.get());
    let limits = device.limits();
    if bytes < ReceiverTable::disabled_storage().len() as u64
        || bytes % 16 != 0
        || bytes > u64::from(limits.max_storage_buffer_binding_size)
        || bytes > limits.max_buffer_size
    {
        return;
    }
    let raw = device.wgpu_device();
    let shader = raw.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("complete authored C3 resolve"),
        source: wgpu::ShaderSource::Wgsl(include_str!("tile_stock_resolve.wgsl").into()),
    });
    let pipeline = raw.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("complete authored C3 resolve"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment"),
            compilation_options: Default::default(),
            targets: &[],
        }),
        multiview_mask: None,
        cache: None,
    });
    early.pipeline = Some(pipeline.into());
    let measure = companion.is_some();
    early.resolve = std::array::from_fn(|_| Some(Resolve::new(&device, bytes, measure)));
    if let Some(companion) = companion {
        early.c2_resolve[0] = Some(Resolve::new(&device, bytes, measure));
        if companion.0.c2_mirror_enabled() {
            early.c2_resolve[1] = Some(Resolve::new(&device, bytes, measure));
        }
    }
}
