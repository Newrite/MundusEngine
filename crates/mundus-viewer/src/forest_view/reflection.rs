//! Independent reflected color selection over the live forest's shared model owners.

use super::*;
use crate::render::water::{ForestCapture, Mirror};
use bevy::{
    camera::CameraProjection,
    core_pipeline::prepass::DepthPrepass,
    pbr::{PlanarBinding, PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver},
};

#[derive(Clone, Copy)]
struct Request {
    link: PlanarWaterLink,
    world_from_view: Mat4,
    clip_from_view: Mat4,
    size: UVec2,
    wanted: Coverage,
}

#[derive(Default)]
pub(super) struct View {
    request: Option<Request>,
    installed: Option<Arc<MirrorPacket>>,
}

struct MirrorPacket {
    shared: Arc<Installed>,
    link: PlanarWaterLink,
    packet: StaticMeshPrimaryPacket,
    aliases: [Box<[Entity]>; 2],
    applied: AtomicU8,
}

impl View {
    pub(super) fn update_request(
        &mut self,
        capture: Option<ForestCapture>,
        room: Entity,
        main_eye: Entity,
        footprint: &Footprint,
        bands: &HlodDistanceBands,
        request: HlodRequest,
    ) {
        self.request = capture.and_then(|capture| {
            if capture.root != room
                || capture.link.eye != main_eye
                || capture.link.mirror == main_eye
            {
                return None;
            }
            let previous = self
                .installed
                .as_ref()
                .filter(|installed| installed.link == capture.link)
                .map_or(Coverage::Source, |installed| {
                    Coverage::load(&installed.applied)
                });
            let wanted = footprint
                .demand(
                    capture.pose.translation.to_array(),
                    bands,
                    request,
                    previous,
                )?
                .coverage;
            if wanted == Coverage::Source {
                return None;
            }
            let global = GlobalTransform::from(capture.pose);
            let world_from_view = global.to_matrix();
            let clip_from_view = capture.projection.get_clip_from_view();
            let frustum = capture.projection.compute_frustum(&global);
            let bounds = footprint.parent.1;
            let [min, max] = [bounds.min, bounds.max].map(Vec3::from_array);
            if !clip_from_view.is_finite()
                || !clip_keeps_group(capture.pose, capture.link.plane_height, bounds)
                || !frustum.intersects_obb(
                    &Aabb::from_min_max(min, max),
                    &Affine3A::IDENTITY,
                    true,
                    false,
                )
            {
                return None;
            }
            Some(Request {
                link: capture.link,
                world_from_view,
                clip_from_view,
                size: capture.size,
                wanted,
            })
        });
    }

    pub(super) fn requested(&self) -> bool {
        self.request.is_some()
    }

    pub(super) fn wants_parent(&self) -> bool {
        self.request
            .is_some_and(|request| request.wanted == Coverage::Parent)
    }

    pub(super) fn withdraw(&mut self, commands: &mut Commands) {
        self.request = None;
        self.withdraw_aliases(commands);
    }

    fn withdraw_aliases(&mut self, commands: &mut Commands) {
        let Some(old) = self.installed.take() else {
            return;
        };
        if let Ok(mut eye) = commands.get_entity(old.link.mirror) {
            eye.remove::<(
                StaticMeshPrimaryPacket,
                CpuVisibilitySelection,
                CpuVisibilitySelectionStats,
            )>();
        }
        for aliases in &old.aliases {
            despawn_aliases(commands, aliases, &[]);
        }
    }

    pub(super) fn sync(
        &mut self,
        shared: Option<&Arc<Installed>>,
        node: &NodePacket,
        room: Entity,
        layers: &RenderLayers,
        commands: &mut Commands,
    ) {
        let (Some(request), Some(shared)) = (self.request, shared) else {
            self.withdraw_aliases(commands);
            return;
        };
        if self
            .installed
            .as_ref()
            .is_some_and(|old| old.link == request.link && Arc::ptr_eq(&old.shared, shared))
        {
            return;
        }
        self.withdraw_aliases(commands);
        let mirror = request.link.mirror;
        if commands.get_entity(mirror).is_err() {
            return;
        }
        // The source partition and ManagedVisibilityCandidate tags are shared
        // with the primary transaction. The representatives belong to one eye.
        let aliases = shared.tiers().map(|tier| {
            tier.into_iter()
                .flat_map(|tier| tier.ranges.iter().zip(&tier.bindings).zip(node.buckets()))
                .filter_map(|((range, binding), bucket)| {
                    let bounds = bucket.parent.bounds?;
                    Some(
                        commands
                            .spawn((
                                ChildOf(room),
                                Visibility::Visible,
                                Transform::IDENTITY,
                                layers.clone(),
                                Aabb::from_min_max(
                                    Vec3::from_array(bounds.min),
                                    Vec3::from_array(bounds.max),
                                ),
                                Mesh3d(binding.mesh.clone()),
                                MeshMaterial3d(binding.material.clone()),
                                ListedVisibilityCandidate,
                                range.for_eye(mirror),
                            ))
                            .id(),
                    )
                })
                .collect::<Box<[_]>>()
        });
        if aliases
            .iter()
            .zip(shared.tiers())
            .any(|(aliases, tier)| tier.is_some_and(|tier| aliases.len() != tier.bindings.len()))
        {
            for aliases in &aliases {
                despawn_aliases(commands, aliases, &[]);
            }
            return;
        }
        let sources = shared.source_entities.iter().copied().map(Into::into);
        let children = aliases[0].iter().copied().map(Into::into);
        let packet = if shared.distinct_parent {
            StaticMeshPrimaryPacket::with_tier_aliases(
                shared.id,
                sources,
                children,
                aliases[1].iter().copied().map(Into::into),
            )
        } else {
            StaticMeshPrimaryPacket::new(shared.id, sources, children)
        };
        let Some(packet) = packet else {
            for aliases in &aliases {
                despawn_aliases(commands, aliases, &[]);
            }
            return;
        };
        commands.entity(mirror).insert((
            packet.clone(),
            packet.overlap_selection(),
            CpuVisibilitySelectionStats::default(),
        ));
        self.installed = Some(Arc::new(MirrorPacket {
            shared: shared.clone(),
            link: request.link,
            packet,
            aliases,
            applied: AtomicU8::new(Coverage::Source as u8),
        }));
    }
}

// Keep a whole packet under one owner. Crossing the oblique water plane or
// reaching the camera's perspective divide uses the ordinary reflected path.
fn clip_keeps_group(pose: Transform, water_height: f32, bounds: Bounds) -> bool {
    let [min, max] = [bounds.min, bounds.max].map(|point| Vec3::from_array(point).as_dvec3());
    let axis = (*pose.forward()).as_dvec3();
    if !axis.is_finite() || !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
        return false;
    }
    let offset = min.midpoint(max) - pose.translation.as_dvec3();
    let half = (max - min) * 0.5;
    let pad = 64. * f64::from(f32::EPSILON) * (offset.abs() + half).max_element().max(1.);
    min.y - f64::from(water_height) > pad && axis.dot(offset) - axis.abs().dot(half) > pad
}

#[derive(Resource, Default)]
struct Frame {
    last: Option<Arc<MirrorPacket>>,
    target: Option<Target>,
    tiers: [RenderTier; 2],
    applied: Coverage,
}

struct Target {
    request: Request,
    render_eye: Entity,
    packet: Arc<MirrorPacket>,
    node: Arc<NodePacket>,
    application_frame: u32,
    visits: Option<CpuVisibilitySelectionStats>,
    trace: bool,
}

pub(super) fn install(app: &mut App) {
    app.sub_app_mut(RenderApp)
        .init_resource::<Frame>()
        .add_systems(ExtractSchedule, extract)
        .add_systems(
            Render,
            (
                publish
                    .after(PrepareStaticMeshInstances)
                    .after(bevy::pbr::deferred::prepare_deferred_lighting_pipelines)
                    .in_set(RenderSystems::PrepareBindGroups),
                observe
                    .after(RenderSystems::Render)
                    .before(RenderSystems::Cleanup),
            ),
        );
}

fn extract(
    mut frame: ResMut<Frame>,
    owner: Extract<Res<ForestView>>,
    startup: Extract<Res<ForestStartup>>,
    stream: Extract<Res<Stream>>,
    mirror: Extract<Res<Mirror>>,
    cameras: Extract<
        Query<
            (
                RenderEntity,
                &Camera,
                &GlobalTransform,
                &PlanarWaterCapture,
                Option<&CpuVisibilitySelectionStats>,
            ),
            (
                With<NoIndirectDrawing>,
                With<DeferredPrepass>,
                With<DepthPrepass>,
            ),
        >,
    >,
    receivers: Extract<Query<(&Camera, &PlanarWaterReceiver)>>,
    app_frame: Extract<Res<FrameCount>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Res<TextureStream>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    queue: Res<RenderQueue>,
) {
    frame.target = None;
    frame.applied = Coverage::Source;
    for tier in &mut frame.tiers {
        tier.assets_ready = false;
        tier.images.clear();
    }
    let installed = owner
        .node
        .as_ref()
        .and_then(|node| node.reflection.installed.as_ref());
    if !matches!((&frame.last, installed), (Some(old), Some(new)) if Arc::ptr_eq(old, new))
        && let Some(old) = std::mem::replace(&mut frame.last, installed.cloned())
    {
        queue.on_submitted_work_done(move || drop(old));
    }
    let Some(node) = &owner.node else { return };
    let (Some(installed), Some(request), Some(partition), Some(capture)) = (
        installed,
        node.reflection.request,
        node.partition(),
        mirror.forest_capture(),
    ) else {
        return;
    };
    let current = startup.with_current_main_packet(&stream, |input| {
        Arc::ptr_eq(input.packet, &node.packet) && partition.is_current(&stream, input.request)
    });
    let Ok((render_eye, camera, transform, link, visits)) = cameras.get(request.link.mirror) else {
        return;
    };
    let Ok((receiver_camera, receiver)) = receivers.get(request.link.eye) else {
        return;
    };
    if current != Some(true)
        || request.link != capture.link
        || request.link != installed.link
        || request.link != link.0
        || request.link != receiver.0
        || !receiver_camera.is_active
        || !camera.is_active
        || camera.viewport.is_some()
        || camera.physical_viewport_size() != Some(request.size)
        || transform.to_matrix() != request.world_from_view
        || camera.clip_from_view() != request.clip_from_view
    {
        return;
    }
    for (tier, shared) in frame.tiers.iter_mut().zip(installed.shared.tiers()) {
        let Some(shared) = shared else { continue };
        tier.refresh(shared, &node.packet, &geometry, &textures, &materials);
    }
    frame.target = Some(Target {
        request,
        render_eye,
        packet: installed.clone(),
        node: node.packet.clone(),
        application_frame: app_frame.0,
        visits: visits.copied(),
        trace: owner.trace_frames,
    });
}

fn publish(
    mut frame: ResMut<Frame>,
    mut rows: ResMut<StaticMeshInstanceBuffers>,
    images: Res<RenderAssets<GpuImage>>,
    phases: StaticMeshPacketPhases,
    view: DeferredReadiness,
    pipelines: Res<PipelineCache>,
    mirrors: Query<(&PlanarWaterCapture, &ExtractedView)>,
    receivers: Query<(&PlanarWaterReceiver, &ExtractedView), With<PlanarBinding>>,
) {
    let Some(target) = &frame.target else { return };
    let Ok((capture, mirror)) = mirrors.get(target.render_eye) else {
        return;
    };
    let Ok((receiver, eye)) = receivers.single() else {
        return;
    };
    let request = target.request;
    if request.link != receiver.0
        || request.link != capture.0
        || eye.retained_view_entity.main_entity.id() != request.link.eye
        || mirror.retained_view_entity.main_entity.id() != request.link.mirror
        || mirror.viewport.x != 0
        || mirror.viewport.y != 0
        || UVec2::new(mirror.viewport.z, mirror.viewport.w) != request.size
        || mirror.world_from_view.to_matrix() != request.world_from_view
        || mirror.clip_from_view != request.clip_from_view
        || view.view_ready(request.link.mirror, &pipelines) != Ok(true)
    {
        return;
    }
    let fallback = if request.wanted == Coverage::Parent {
        Coverage::Children
    } else {
        Coverage::Source
    };
    for coverage in [request.wanted, fallback] {
        let (Some(frontier), Some(slot)) =
            (coverage.frontier(), target.packet.shared.slot(coverage))
        else {
            continue;
        };
        let tier = &frame.tiers[slot];
        if tier.ready(&images)
            && rows.commit_primary_ranges(
                target.render_eye,
                &target.packet.packet,
                frontier,
                &phases,
            )
        {
            frame.applied = coverage;
            return;
        }
    }
}

fn observe(frame: Res<Frame>, rows: Res<StaticMeshInstanceBuffers>) {
    let Some(target) = &frame.target else {
        if let Some(last) = &frame.last {
            last.applied
                .store(Coverage::Source as u8, Ordering::Release);
        }
        return;
    };
    let applied = frame.applied;
    let old = Coverage::load(&target.packet.applied);
    target
        .packet
        .applied
        .store(applied as u8, Ordering::Release);
    if !target.trace && old == applied {
        return;
    }
    let mut commands = [0u64; 6];
    let mut instances = [0u64; 6];
    let mut instances_exact = true;
    let mut indices = [0u64; 6];
    let mut owners = Vec::new();
    let mut authored_lod = None;
    if let Some(slot) = target.packet.shared.slot(applied)
        && let Some(shared) = target.packet.shared.tiers()[slot]
    {
        authored_lod = Some(shared.authored_lod);
        for ((&alias, &storage), bucket) in target.packet.aliases[slot]
            .iter()
            .zip(&shared.storage)
            .zip(target.node.buckets())
        {
            if let Some(receipt) = rows.partition_receipt(alias.into(), target.render_eye) {
                for i in 0..6 {
                    let mask = receipt.masks[i];
                    instances_exact &= mask.count_ones() == receipt.draws[i];
                    instances[i] += if mask & (1 << 4) != 0 {
                        bucket.parent.rows.len() as u64
                    } else {
                        bucket
                            .children
                            .iter()
                            .enumerate()
                            .filter(|(child, _)| mask & (1 << child) != 0)
                            .map(|(_, span)| span.rows.len() as u64)
                            .sum::<u64>()
                    };
                    commands[i] += u64::from(receipt.draws[i]);
                    indices[i] += receipt.index_references[i];
                }
                owners.push((
                    storage.to_bits(),
                    receipt.model_buffer,
                    receipt.model_writes,
                    receipt.model_bytes_written,
                ));
            }
        }
    }
    let source = rows.primary_source_receipt(target.render_eye, &target.packet.packet);
    info!(app_frame = target.application_frame,
        camera = target.request.link.mirror.to_bits(), eye = target.request.link.eye.to_bits(),
        generation = target.request.link.revision, packet = target.packet.packet.generation().get(),
        wanted = ?target.request.wanted, ?applied, ?authored_lod, ?commands,
        instances = ?instances_exact.then_some(instances), ?indices, ?source,
        ?owners, visits = ?target.visits, "forest reflected color packet recorded");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_must_stay_above_water_and_in_front_of_the_reflected_eye() {
        let eye = Transform::from_xyz(0., -2., 0.);
        let intact = Bounds {
            min: [-1., 1., -6.],
            max: [1., 8., -3.],
        };
        assert!(clip_keeps_group(eye, 0., intact));
        assert!(!clip_keeps_group(eye, 1., intact));
        assert!(!clip_keeps_group(eye, 2., intact));
        assert!(!clip_keeps_group(
            eye,
            0.,
            Bounds {
                max: [1., 8., 0.],
                ..intact
            }
        ));
        assert!(!clip_keeps_group(
            eye,
            0.,
            Bounds {
                max: [1., 8., 1.],
                ..intact
            }
        ));
    }
}
