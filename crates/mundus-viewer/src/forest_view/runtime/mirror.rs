//! The scoped forest color consumer for the linked ordinary mirror.

use bevy::{
    camera::visibility::CpuVisibilityScopes,
    camera::{CameraProjection, Hdr, NormalizedRenderTarget, RenderTarget, primitives::Frustum},
    core_pipeline::prepass::{DeferredPrepass, DepthPrepass},
    ecs::system::SystemParam,
    pbr::{
        PlanarBinding, PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver,
        StaticMeshPrimaryCut, StaticMeshPrimaryIntent, StaticMeshPrimaryPacket,
        StaticMeshRangeFrontier, WaterEyeTarget,
    },
    prelude::*,
    render::view::{ExtractedView, NoIndirectDrawing},
    window::PrimaryWindow,
};

use super::grazing::CameraStamp;
use crate::render::{MainEye, water::Mirror};

type CaptureCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera,
        &'static GlobalTransform,
        &'static RenderTarget,
        &'static PlanarWaterCapture,
        Option<&'static mut StaticMeshPrimaryCut>,
        Option<&'static mut CpuVisibilityScopes>,
    ),
    (
        With<Hdr>,
        With<DeferredPrepass>,
        With<DepthPrepass>,
        With<NoIndirectDrawing>,
        Without<MainEye>,
        Without<StaticMeshPrimaryPacket>,
    ),
>;

#[derive(SystemParam)]
pub(super) struct Cameras<'w, 's> {
    mirror: Option<Res<'w, Mirror>>,
    window: Query<'w, 's, Entity, With<PrimaryWindow>>,
    receivers: Query<
        'w,
        's,
        (
            &'static Camera,
            &'static RenderTarget,
            &'static PlanarWaterReceiver,
        ),
        (With<MainEye>, With<Hdr>),
    >,
    captures: CaptureCameras<'w, 's>,
}

pub(super) struct View<'w> {
    pub(super) optics: Optics,
    pub(super) position: Vec3,
    pub(super) frustum: Frustum,
    pub(super) raster: Option<CameraStamp>,
    pub(super) cut: Option<Mut<'w, StaticMeshPrimaryCut>>,
    pub(super) selections: Option<Mut<'w, CpuVisibilityScopes>>,
}

impl Cameras<'_, '_> {
    pub(super) fn current(&mut self, receiver: Entity, room: Entity) -> Option<View<'_>> {
        // This recipe exists only when planar_forest_hlod is opted in and the
        // ordinary water producer (rather than the compact producer) owns it.
        let capture = self.mirror.as_ref()?.forest_capture()?;
        let link = capture.link;
        let window = self.window.single().ok()?;
        if capture.root != room
            || link.eye != receiver
            || link.mirror == receiver
            || link.eye_target != WaterEyeTarget::Window(window)
        {
            return None;
        }
        let (eye, receiver_target, receiver_marker) = self.receivers.get(receiver).ok()?;
        let (mirror, pose, target, marker, cut, selections) =
            self.captures.get_mut(link.mirror).ok()?;
        let extent = eye.physical_viewport_size()?;
        let world_from_view = pose.to_matrix();
        let clip_from_view = mirror.clip_from_view();
        if !eye.is_active
            || !mirror.is_active
            || eye.invert_culling
            || mirror.invert_culling
            || mirror.order >= eye.order
            || mirror.viewport.is_some()
            || mirror.physical_viewport_size() != Some(capture.size)
            || capture.size.min_element() == 0
            || capture.size != UVec2::new(extent.x.div_ceil(2), extent.y.div_ceil(2))
            || receiver_marker.0 != link
            || marker.0 != link
            || !matches!(receiver_target.normalize(Some(window)), Some(NormalizedRenderTarget::Window(target)) if target.entity() == window)
            || target.as_image()?.id() != link.mirror_target
            || !world_from_view.is_finite()
            || !clip_from_view.is_finite()
            || world_from_view != GlobalTransform::from(capture.pose).to_matrix()
            || clip_from_view != capture.projection.get_clip_from_view()
        {
            return None;
        }
        Some(View {
            optics: Optics {
                link,
                world_from_view,
                clip_from_view,
                size: capture.size,
            },
            position: pose.translation(),
            // Rebuild from the matching oblique projection.
            frustum: capture.projection.compute_frustum(pose),
            raster: CameraStamp::current(mirror, world_from_view),
            cut,
            selections,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Optics {
    pub(super) link: PlanarWaterLink,
    world_from_view: Mat4,
    clip_from_view: Mat4,
    size: UVec2,
}

impl Optics {
    pub(super) fn intent(
        self,
        packet: &StaticMeshPrimaryPacket,
        frame: u32,
    ) -> StaticMeshPrimaryIntent {
        StaticMeshPrimaryIntent::planar(
            packet,
            frame,
            StaticMeshRangeFrontier::Parent,
            self.link,
            self.world_from_view,
            self.clip_from_view,
            self.size,
        )
    }

    pub(super) fn binding<'a>(
        self,
        capture: (&PlanarWaterCapture, &ExtractedView),
        receiver: (&PlanarWaterReceiver, &ExtractedView, &'a PlanarBinding),
    ) -> Option<&'a PlanarBinding> {
        let (capture, mirror) = capture;
        let (receiver, eye, binding) = receiver;
        if capture.0 != self.link
            || receiver.0 != self.link
            || mirror.retained_view_entity.main_entity.id() != self.link.mirror
            || eye.retained_view_entity.main_entity.id() != self.link.eye
            || mirror.viewport != UVec4::new(0, 0, self.size.x, self.size.y)
            || mirror.world_from_view.to_matrix() != self.world_from_view
            || mirror.clip_from_view != self.clip_from_view
        {
            return None;
        }
        // The lease validates the binding's actual producer for this packet.
        Some(binding)
    }
}
