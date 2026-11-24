//! Select the normal main eye's Update residuals from physically submitted cuts.

use bevy::{
    camera::RenderTarget, core_pipeline::prepass::DeferredPrepass, diagnostic::FrameCount,
    ecs::system::SystemParam, prelude::*, render::view::NoIndirectDrawing, window::WindowRef,
};

use crate::{
    Pilot, SceneIndex,
    forest_spatial::ForestTierScope,
    forest_tier_startup::ForestTierStartup,
    geometry::MeshStream,
    render::{MainEye, Surface},
    stream::{
        PlacementDemand, Stream,
        forest_projection::{
            ForestProjectionCache, ForestProjectionPass, ForestStandbyGrant,
            scoped::{
                ScopedForestCut, ScopedForestGrant, ScopedForestView, ScopedProjectionInputs,
            },
        },
    },
    texture::TextureStream,
};

use super::ForestRuntime;

pub(super) fn install(app: &mut App) {
    app.init_resource::<ForestProjectionCache>().add_systems(
        Update,
        (
            select_main
                .after(crate::render::update_views)
                .before(crate::stream::update_placement_demand),
            restore_after_textures
                .after(crate::texture::update)
                .before(crate::geometry::update),
        ),
    );
}

type MainView<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static Camera, &'static RenderTarget),
    (
        With<MainEye>,
        With<DeferredPrepass>,
        With<NoIndirectDrawing>,
    ),
>;

#[derive(SystemParam)]
struct Selection<'w, 's> {
    eye: MainView<'w, 's>,
    startup: Res<'w, ForestTierStartup>,
    runtime: Res<'w, ForestRuntime>,
    stream: ResMut<'w, Stream>,
    pilot: Res<'w, Pilot>,
    surface: Res<'w, Surface>,
    index: Res<'w, SceneIndex>,
    geometry: Res<'w, MeshStream>,
    materials: Res<'w, Assets<StandardMaterial>>,
    textures: Res<'w, TextureStream>,
    frame: Res<'w, FrameCount>,
}

fn select_main(mut input: Selection, mut cache: ResMut<ForestProjectionCache>) {
    let pass = ForestProjectionPass::Main;
    let space = input.pilot.space.as_str();
    let current = (|| {
        let (eye, camera, target) = input.eye.single().ok()?;
        if eye != input.surface.main_camera
            || !camera.is_active
            || !matches!(target, RenderTarget::Window(WindowRef::Primary))
            || camera.physical_viewport_size()?.min_element() == 0
        {
            return None;
        }
        let scope = input.startup.request_scope(&input.stream)?;
        if scope.source.space().id != space
            || input.stream.ready_forest_room(space, eye) != Some(scope.room)
        {
            return None;
        }
        let tier = ForestTierScope {
            room: scope.room,
            authority: scope.authority,
            request: scope.request,
            geometry_manifest: input.geometry.forest_geometry_manifest()?,
        };
        Some((eye, tier))
    })();
    let Some((eye, tier)) = current else {
        cache.scoped.clear_view(pass);
        return;
    };
    let grant = ScopedForestGrant {
        max_roots_per_view: input.startup.request_max_nodes(),
        standby: ForestStandbyGrant {
            max_source_draws: input.startup.source_draw_grant(),
            max_retained_bytes: input.stream.static_mesh_batch_gpu_bytes,
        },
    };
    let cuts: Vec<_> = input
        .runtime
        .active_cuts()
        .filter_map(|active| {
            let cut = active.cut();
            let scope = cut.scope();
            if scope.eye != eye || scope.tier != tier {
                return None;
            }
            // The renderer writes this receipt in Cleanup, after its opaque and
            // masked commands really emitted.
            let completed_frame = active.completed_frame()?;
            cut.current(&input.stream).then(|| {
                (
                    ScopedForestCut {
                        scope,
                        packet: active.packet(),
                        completed_frame,
                        backing: active.cut_handle(),
                    },
                    cut.source_sections(),
                )
            })
        })
        .take(grant.max_roots_per_view)
        .collect();
    cache.scoped.replace_view(
        ScopedForestView {
            pass,
            eye,
            source_eye: eye,
            room: tier.room,
            space,
        },
        cuts,
        &mut ScopedProjectionInputs {
            stream: &mut input.stream,
            geometry: &input.geometry,
            textures: &input.textures,
            materials: &input.materials,
            slots: &input.index.2,
            frame: input.frame.0,
        },
        grant,
    );
}

fn restore_after_textures(
    mut cache: ResMut<ForestProjectionCache>,
    mut demand: ResMut<PlacementDemand>,
    stream: Res<Stream>,
    geometry: Res<MeshStream>,
    mut textures: ResMut<TextureStream>,
    materials: Res<Assets<StandardMaterial>>,
) {
    if cache
        .scoped
        .revoke_invalid(&stream, &geometry, &textures, &materials)
        .contains(&true)
    {
        demand.restore_update_scopes(&stream, &cache);
        textures.apply_placement_demand(&demand, Some(&cache));
    }
}
