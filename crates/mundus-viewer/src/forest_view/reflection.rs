//! Independent reflected color selection over the live forest's shared model owners.

use super::*;
use crate::{
    render::water::{ForestCapture, Mirror},
    stream::forest_projection::ForestViewCut,
};
use bevy::camera::RenderTarget;
use bevy::{
    camera::{CameraProjection, CameraUpdateSystems, Hdr},
    core_pipeline::prepass::DepthPrepass,
    pbr::{PlanarBinding, PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver},
    transform::TransformSystems,
};
use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq)]
struct Request {
    link: PlanarWaterLink,
    world_from_view: Mat4,
    clip_from_view: Mat4,
    size: UVec2,
    wanted: Coverage,
}

#[derive(Clone, Copy)]
struct SparseSubmission {
    extracted_frame: u32,
    request: Request,
}

impl SparseSubmission {
    fn reaches_update(extracted_frame: u32, update_frame: u32) -> bool {
        // Last increments FrameCount before Extract. A synchronous predecessor
        // therefore has this Update's label. While that predecessor is in
        // flight, the pipeline can expose the one previous physical submission.
        extracted_frame == update_frame || extracted_frame == update_frame.wrapping_sub(1)
    }

    fn matches(self, update_frame: u32, request: Request) -> Result<u32, &'static str> {
        if !Self::reaches_update(self.extracted_frame, update_frame) {
            return Err("stale physical mirror submission");
        }
        if self.request != request {
            return Err("submitted mirror recipe changed");
        }
        Ok(self.extracted_frame)
    }
}

struct SparseMirrorAuthority(Mutex<Option<Result<SparseSubmission, &'static str>>>);

impl SparseMirrorAuthority {
    fn new() -> Self {
        Self(Mutex::new(Some(Err(
            "waiting for a physical mirror submission",
        ))))
    }

    fn publish(&self, next: Result<SparseSubmission, &'static str>) {
        if let Ok(mut receipt) = self.0.lock()
            && let Some(current) = receipt.as_mut()
        {
            *current = next;
        }
    }

    fn read(&self) -> Result<SparseSubmission, &'static str> {
        (*self
            .0
            .lock()
            .map_err(|_| "mirror submission lock poisoned")?)
        .ok_or("mirror submission withdrawn")?
    }

    fn withdraw(&self) {
        if let Ok(mut receipt) = self.0.lock() {
            *receipt = None;
        }
    }
}

/// Evidence of this packet's actual mirrored opaque/mask pass and receiver.
/// A later real submission may refresh the same recipe but cannot change it.
#[derive(Clone)]
pub(crate) struct SparseMirrorWitness {
    authority: Arc<SparseMirrorAuthority>,
    observed: SparseSubmission,
}

impl SparseMirrorWitness {
    pub(crate) fn frame(&self) -> u32 {
        self.observed.extracted_frame
    }

    pub(crate) fn is_current(&self) -> bool {
        self.authority
            .read()
            .is_ok_and(|current| current.request == self.observed.request)
    }
}

impl Request {
    fn camera_matches(
        self,
        camera: &Camera,
        transform: &GlobalTransform,
        capture: &PlanarWaterCapture,
        receiver_camera: &Camera,
        receiver: &PlanarWaterReceiver,
    ) -> bool {
        camera.is_active
            && receiver_camera.is_active
            && camera.order < receiver_camera.order
            && camera.viewport.is_none()
            && camera.physical_viewport_size() == Some(self.size)
            && receiver_camera
                .physical_viewport_size()
                .is_some_and(|extent| {
                    UVec2::new(extent.x.div_ceil(2), extent.y.div_ceil(2)) == self.size
                })
            && self.link == capture.0
            && self.link == receiver.0
            && transform.to_matrix() == self.world_from_view
            && camera.clip_from_view() == self.clip_from_view
    }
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
    sparse_submission: Arc<SparseMirrorAuthority>,
}

impl View {
    pub(super) fn sparse_cut<'a>(
        &'a self,
        node: &'a Node,
        capture: ForestCapture,
        frame: u32,
        input: &'a str,
        camera: (
            &Camera,
            &GlobalTransform,
            &PlanarWaterCapture,
            &RenderTarget,
        ),
        receiver: (&Camera, &PlanarWaterReceiver, &RenderTarget),
    ) -> Result<(ForestViewCut<'a>, Result<SparseMirrorWitness, &'static str>), &'static str> {
        let request = self.request.ok_or("missing prior mirror request")?;
        let installed = self.installed.as_ref().ok_or("missing mirror packet")?;
        let (camera, transform, marker, target) = camera;
        let (receiver_camera, receiver, receiver_target) = receiver;
        if capture.root != node.root
            || capture.link.eye != node.eye
            || capture.link != request.link
            || installed.link != request.link
        {
            return Err("mirror link or room changed");
        }
        if capture.size != request.size
            || GlobalTransform::from(capture.pose).to_matrix() != request.world_from_view
            || capture.projection.get_clip_from_view() != request.clip_from_view
        {
            return Err("desired mirror camera changed");
        }
        if !matches!(target, RenderTarget::Image(image) if image.handle.id() == request.link.mirror_target)
            || crate::render::water::eye_target(
                receiver_target,
                match request.link.eye_target {
                    bevy::pbr::WaterEyeTarget::Window(window) => Some(window),
                    bevy::pbr::WaterEyeTarget::Image(_) => None,
                },
            ) != Some(request.link.eye_target)
            || !request.camera_matches(camera, transform, marker, receiver_camera, receiver)
        {
            return Err("live reciprocal camera or target does not match");
        }
        let coverage = match request.wanted {
            Coverage::Parent => ForestSourceCoverage::Parent,
            Coverage::Children => ForestSourceCoverage::Children([true; 4]),
            Coverage::Source => return Err("mirror wants ordinary source"),
        };
        let frontier = request
            .wanted
            .frontier()
            .ok_or("mirror wants ordinary source")?;
        let submission = installed.sparse_submission.read().and_then(|receipt| {
            receipt.matches(frame, request)?;
            Ok(SparseMirrorWitness {
                authority: installed.sparse_submission.clone(),
                observed: receipt,
            })
        });
        Ok((
            ForestViewCut {
                source_eye: node.eye,
                room: node.root,
                space: input,
                packet: &node.packet,
                coverage,
                renderer_frontier: frontier,
            },
            submission,
        ))
    }

    pub(super) fn tier_is_ready(
        &self,
        wanted: StaticMeshRangeFrontier,
        node: &NodePacket,
        geometry: &MeshStream,
        textures: &TextureStream,
        materials: &Assets<StandardMaterial>,
    ) -> bool {
        let Some(installed) = &self.installed else {
            return false;
        };
        let coverage = match wanted {
            StaticMeshRangeFrontier::Children => Coverage::Children,
            StaticMeshRangeFrontier::Parent => Coverage::Parent,
        };
        tier_is_ready(installed, coverage, node, geometry, textures, materials)
    }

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
        self.request.is_some_and(|request| {
            request.wanted == Coverage::Parent
                || self.installed.as_ref().is_some_and(|installed| {
                    installed.link == request.link
                        && Coverage::load(&installed.applied) == Coverage::Parent
                })
        })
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
                StaticMeshPrimaryIntent,
                CpuVisibilitySelection,
                CpuVisibilitySelectionStats,
            )>();
        }
        old.packet.withdraw_steady();
        old.sparse_submission.withdraw();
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
            sparse_submission: Arc::new(SparseMirrorAuthority::new()),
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
    sources: Vec<ForestSourceDraw>,
    target_staged: bool,
    planar_confirmed: bool,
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

pub(super) fn install(app: &mut App, steady: bool) {
    if steady {
        app.add_systems(
            PostUpdate,
            issue_intent
                .after(TransformSystems::Propagate)
                .after(CameraUpdateSystems)
                .after(bevy::asset::AssetEventSystems)
                .in_set(RequestStaticMeshPrimary),
        );
        if std::env::var("MUNDUS_FOREST_MAIN_RECEIPTS").as_deref() == Ok("1") {
            app.sub_app_mut(RenderApp).add_systems(
                Render,
                trace_vendor_sparse_completion.in_set(RenderSystems::PostCleanup),
            );
        }
    }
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

fn trace_vendor_sparse_completion(frame: Res<Frame>, mut printed: Local<bool>) {
    if *printed {
        return;
    }
    let Some(target) = frame.target.as_ref().filter(|target| target.trace) else {
        return;
    };
    let Ok(observed) = target.packet.sparse_submission.read() else {
        return;
    };
    if observed.extracted_frame != target.application_frame {
        return;
    }
    let vendor_completed = target.packet.packet.completed_frontier();
    info!(
        app_frame = target.application_frame,
        ?vendor_completed,
        "forest reflected physical and advisory completion"
    );
    *printed = true;
}

#[expect(
    clippy::too_many_arguments,
    reason = "the exact live room, planar view and asset witnesses"
)]
fn issue_intent(
    owner: Res<ForestView>,
    startup: Res<ForestStartup>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    frame: Res<FrameCount>,
    mirror: Res<Mirror>,
    mirrors: Query<
        (
            &Camera,
            &GlobalTransform,
            &PlanarWaterCapture,
            &RenderTarget,
        ),
        (
            With<Hdr>,
            With<DeferredPrepass>,
            With<DepthPrepass>,
            With<NoIndirectDrawing>,
        ),
    >,
    receivers: Query<(&Camera, &PlanarWaterReceiver), (With<MainEye>, With<Hdr>)>,
    geometry: Res<MeshStream>,
    textures: Res<TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
    mut commands: Commands,
) {
    let Some(node) = &owner.node else { return };
    let (Some(packet), Some(request), Some(partition), Some(capture)) = (
        &node.reflection.installed,
        node.reflection.request,
        node.partition(),
        mirror.forest_capture(),
    ) else {
        return;
    };
    let Ok((camera, transform, captured, target)) = mirrors.get(request.link.mirror) else {
        return;
    };
    let Ok((receiver_camera, receiver)) = receivers.get(request.link.eye) else {
        return;
    };
    if capture.root != node.root
        || capture.link != request.link
        || packet.link != request.link
        || !matches!(target, RenderTarget::Image(image) if image.handle.id() == request.link.mirror_target)
        || !request.camera_matches(camera, transform, captured, receiver_camera, receiver)
        || !current_source(node, partition, &startup, &stream, &pilot.space)
    {
        return;
    }
    let ready = |coverage| {
        tier_is_ready(
            packet,
            coverage,
            &node.packet,
            &geometry,
            &textures,
            &materials,
        )
    };
    let previous = Coverage::load(&packet.applied);
    let Some(frontier) = intended_frontier(request.wanted, previous, ready) else {
        return;
    };
    commands
        .entity(request.link.mirror)
        .insert(StaticMeshPrimaryIntent::planar(
            &packet.packet,
            frame.0,
            frontier,
            request.link,
            request.world_from_view,
            request.clip_from_view,
            request.size,
        ));
}

fn tier_is_ready(
    installed: &MirrorPacket,
    coverage: Coverage,
    node: &NodePacket,
    geometry: &MeshStream,
    textures: &TextureStream,
    materials: &Assets<StandardMaterial>,
) -> bool {
    installed
        .shared
        .slot(coverage)
        .and_then(|slot| installed.shared.tiers()[slot])
        .is_some_and(|tier| {
            tier.bindings.len() == node.buckets().len()
                && tier
                    .bindings
                    .iter()
                    .zip(node.buckets())
                    .all(|(binding, bucket)| {
                        binding
                            .image(bucket, geometry, textures, materials)
                            .is_some()
                    })
        })
}

fn current_source(
    node: &Node,
    partition: &ForestSourcePartition,
    startup: &ForestStartup,
    stream: &Stream,
    space: &str,
) -> bool {
    startup.with_current_main_packet(stream, |input| {
        input.space == space
            && Arc::ptr_eq(input.packet, &node.packet)
            && partition.is_current(stream, input.request)
    }) == Some(true)
}

fn intended_frontier(
    wanted: Coverage,
    previous: Coverage,
    ready: impl Fn(Coverage) -> bool,
) -> Option<StaticMeshRangeFrontier> {
    let requested = wanted.frontier()?;
    if wanted == previous {
        return ready(wanted).then_some(requested);
    }
    let outgoing = previous.frontier();
    if outgoing.is_some() && !ready(previous) {
        return None;
    }
    if ready(wanted) {
        return Some(requested);
    }
    outgoing.or_else(|| {
        (wanted == Coverage::Parent && ready(Coverage::Children))
            .then_some(StaticMeshRangeFrontier::Children)
    })
}

fn extract(
    mut frame: ResMut<Frame>,
    owner: Extract<Res<ForestView>>,
    startup: Extract<Res<ForestStartup>>,
    stream: Extract<Res<Stream>>,
    pilot: Extract<Res<Pilot>>,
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
    steady: Option<Res<StaticMeshPrimarySteady>>,
) {
    frame.target = None;
    frame.applied = Coverage::Source;
    frame.target_staged = false;
    frame.planar_confirmed = false;
    frame.sources.clear();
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
    let Ok((render_eye, camera, transform, link, visits)) = cameras.get(request.link.mirror) else {
        return;
    };
    let Ok((receiver_camera, receiver)) = receivers.get(request.link.eye) else {
        return;
    };
    if capture.root != node.root
        || request.link != capture.link
        || request.link != installed.link
        || !request.camera_matches(camera, transform, link, receiver_camera, receiver)
        || !current_source(node, partition, &startup, &stream, &pilot.space)
    {
        return;
    }
    for (tier, shared) in frame.tiers.iter_mut().zip(installed.shared.tiers()) {
        let Some(shared) = shared else { continue };
        tier.refresh(shared, &node.packet, &geometry, &textures, &materials);
    }
    if steady
        .as_deref()
        .is_some_and(|steady| !steady.is_exclusive(render_eye, &installed.packet))
        && frame.tiers.iter().any(|tier| tier.assets_ready)
        && let Some(sources) = partition.replaced_draws(&stream, node.packet.request())
    {
        frame.sources.extend(sources);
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
    receivers: Query<(&PlanarWaterReceiver, &ExtractedView, &PlanarBinding)>,
    mut steady: Option<ResMut<StaticMeshPrimarySteady>>,
) {
    let Some(target) = &frame.target else { return };
    let Ok((capture, mirror)) = mirrors.get(target.render_eye) else {
        return;
    };
    let Ok((receiver, eye, binding)) = receivers.single() else {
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
        || !view.geometry_view_ready(target.render_eye, request.link.mirror)
        || view.view_ready(request.link.mirror, &pipelines) != Ok(true)
    {
        return;
    }
    let render_eye = target.render_eye;
    let packet = &target.packet.packet;
    let previous = Coverage::load(&target.packet.applied);
    let planar_confirmed = steady
        .as_deref_mut()
        .is_some_and(|s| s.confirm_planar(render_eye, packet, request.link, binding));
    if let Some(s) = steady.as_deref_mut()
        && let Some(active) = s.frontier(render_eye, packet)
    {
        if planar_confirmed {
            let applied = match active {
                StaticMeshRangeFrontier::Parent => Coverage::Parent,
                StaticMeshRangeFrontier::Children => Coverage::Children,
            };
            let staged = request.wanted != applied
                && request
                    .wanted
                    .frontier()
                    .zip(target.packet.shared.slot(request.wanted))
                    .is_some_and(|(frontier, slot)| {
                        frame.tiers[slot].ready(&images)
                            && s.stage_target(render_eye, packet, frontier, &rows, &phases)
                    });
            frame.applied = applied;
            frame.target_staged = staged;
            frame.planar_confirmed = true;
        }
        return;
    }
    let fallback = if request.wanted == Coverage::Parent || previous == Coverage::Parent {
        Coverage::Children
    } else {
        Coverage::Source
    };
    let choices = [request.wanted, previous, fallback];
    for (i, coverage) in choices.into_iter().enumerate() {
        if choices[..i].contains(&coverage) {
            continue;
        }
        let (Some(frontier), Some(slot)) =
            (coverage.frontier(), target.packet.shared.slot(coverage))
        else {
            continue;
        };
        let tier = &frame.tiers[slot];
        if tier.ready(&images) && rows.commit_primary_ranges(render_eye, packet, frontier, &phases)
        {
            let staged = planar_confirmed
                && !frame.sources.is_empty()
                && steady.as_deref_mut().is_some_and(|s| {
                    s.stage(
                        render_eye,
                        packet,
                        &rows,
                        &phases,
                        frame.sources.iter().map(|draw| {
                            (draw.entity.into(), draw.mesh, draw.material, draw.instances)
                        }),
                    )
                });
            frame.applied = coverage;
            frame.target_staged = staged;
            frame.planar_confirmed = planar_confirmed;
            return;
        }
    }
}

fn observe(
    frame: Res<Frame>,
    rows: Res<StaticMeshInstanceBuffers>,
    steady: Option<Res<StaticMeshPrimarySteady>>,
) {
    let Some(target) = &frame.target else {
        if let Some(last) = &frame.last {
            last.applied
                .store(Coverage::Source as u8, Ordering::Release);
            last.sparse_submission
                .publish(Err("no current mirror extraction"));
        }
        return;
    };
    let applied = frame.applied;
    let old = Coverage::load(&target.packet.applied);
    let eye = target.render_eye;
    let packet = &target.packet.packet;
    let leased = steady.as_deref().filter(|s| s.is_exclusive(eye, packet));
    let submitted =
        leased.is_none_or(|s| frame.planar_confirmed && s.submitted_current(eye, packet, &rows));
    let source = rows.primary_source_receipt(eye, packet);
    // The renderer validates the exact eye, packet, active frontier,
    // physical draw counters and current stock receiver before this point.
    // Publish under the same Extract frame as the physical receipt.
    let sparse_submission = if !frame.planar_confirmed {
        Err("current physical mirror binding unconfirmed")
    } else if leased.is_none() || !submitted {
        Err("current exclusive mirror submission incomplete")
    } else if applied != target.request.wanted {
        Err("physical mirror submitted another frontier")
    } else if !source.is_some_and(|receipt| receipt.draws == [0; 6]) {
        Err("current exclusive mirror source bounds unproved")
    } else {
        Ok(SparseSubmission {
            extracted_frame: target.application_frame,
            request: target.request,
        })
    };
    target.packet.sparse_submission.publish(sparse_submission);
    if submitted {
        target
            .packet
            .applied
            .store(applied as u8, Ordering::Release);
    }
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
            let receipt = if let Some(leased) = leased {
                leased.receipt(eye, alias.into())
            } else {
                rows.partition_receipt(alias.into(), eye)
            };
            if let Some(receipt) = receipt {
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
    info!(app_frame = target.application_frame,
        camera = target.request.link.mirror.to_bits(), eye = target.request.link.eye.to_bits(),
        generation = target.request.link.revision, packet = target.packet.packet.generation().get(),
        wanted = ?target.request.wanted, ?applied, ?authored_lod, ?commands,
        instances = ?instances_exact.then_some(instances), ?indices, ?source,
        ?owners, visits = ?target.visits, exclusive = leased.is_some(), submitted,
        planar_confirmed = frame.planar_confirmed, target_staged = frame.target_staged,
        source_inputs = frame.sources.len(),
        steady_reason = ?steady.as_deref().map(|s| s.reason(eye)), target_reason = ?steady.as_deref().map(|s| s.target_reason(eye)),
        steady_work = ?steady.as_deref().map(|s| s.work(eye)),
        source_demand_visits = ?Option::<usize>::None, source_binding_visits = ?Option::<usize>::None,
        "forest reflected color packet recorded");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_update_uses_the_completed_physical_mirror_epoch_and_recipe() {
        let request = Request {
            link: PlanarWaterLink {
                eye: Entity::PLACEHOLDER,
                mirror: Entity::PLACEHOLDER,
                eye_target: bevy::pbr::WaterEyeTarget::Window(Entity::PLACEHOLDER),
                mirror_target: Handle::<Image>::default().id(),
                plane_height: 0.,
                revision: 9,
            },
            world_from_view: Mat4::from_translation(Vec3::NEG_Y),
            clip_from_view: Mat4::IDENTITY,
            size: UVec2::new(640, 360),
            wanted: Coverage::Parent,
        };
        let stamp = SparseSubmission {
            extracted_frame: 196,
            request,
        };
        let authority = Arc::new(SparseMirrorAuthority::new());
        let witness = SparseMirrorWitness {
            authority: authority.clone(),
            observed: stamp,
        };
        assert!(!witness.is_current());
        authority.publish(Ok(stamp));
        assert!(witness.is_current());
        assert_eq!(stamp.matches(196, request), Ok(196));
        assert_eq!(stamp.matches(197, request), Ok(196));
        assert_eq!(
            stamp.matches(198, request),
            Err("stale physical mirror submission")
        );
        for changed in [
            Request {
                size: UVec2::new(641, 360),
                ..request
            },
            Request {
                world_from_view: Mat4::IDENTITY,
                ..request
            },
            Request {
                clip_from_view: Mat4::from_scale(Vec3::splat(2.)),
                ..request
            },
            Request {
                link: PlanarWaterLink {
                    revision: 10,
                    ..request.link
                },
                ..request
            },
            Request {
                wanted: Coverage::Children,
                ..request
            },
        ] {
            authority.publish(Ok(SparseSubmission {
                request: changed,
                ..stamp
            }));
            assert!(!witness.is_current());
            assert_eq!(
                stamp.matches(197, changed),
                Err("submitted mirror recipe changed")
            );
        }
        authority.publish(Ok(SparseSubmission {
            extracted_frame: 197,
            ..stamp
        }));
        assert!(witness.is_current());
        authority.publish(Err("physical binding no longer current"));
        assert!(!witness.is_current());
        authority.withdraw();
        authority.publish(Ok(stamp));
        assert!(!witness.is_current());
        assert!(SparseSubmission::reaches_update(u32::MAX, 0));
        assert!(!SparseSubmission::reaches_update(0, u32::MAX));
    }

    #[test]
    fn pending_reflected_tiers_keep_a_current_outgoing_owner() {
        let children = |coverage| coverage == Coverage::Children;
        let parent = |coverage| coverage == Coverage::Parent;
        assert_eq!(
            intended_frontier(Coverage::Parent, Coverage::Source, children),
            Some(StaticMeshRangeFrontier::Children)
        );
        assert_eq!(
            intended_frontier(Coverage::Parent, Coverage::Children, children),
            Some(StaticMeshRangeFrontier::Children)
        );
        assert_eq!(
            intended_frontier(Coverage::Children, Coverage::Parent, parent),
            Some(StaticMeshRangeFrontier::Parent)
        );
        assert_eq!(
            intended_frontier(Coverage::Parent, Coverage::Children, |_| true),
            Some(StaticMeshRangeFrontier::Parent)
        );
        assert_eq!(
            intended_frontier(Coverage::Children, Coverage::Parent, children),
            None
        );
        assert_eq!(
            intended_frontier(Coverage::Source, Coverage::Parent, parent),
            None
        );
    }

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
