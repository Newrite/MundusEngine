//! Current native eye and allocator evidence consumed before light visibility.
use super::*;
use bevy::{
    camera::{MainPassResolutionOverride, NormalizedRenderTarget, RenderTarget},
    diagnostic::FrameCount,
    light::{
        directional_shadow_candidates::DirectionalShadowView,
        shadow_spatial::{PrepareShadowCasterCuts, ShadowReceiverRegion},
    },
    pbr::{StockShadowTargets, prepare_lights},
    render::{RenderStartup, camera::TemporalJitter},
    window::PrimaryWindow,
};
use std::sync::{Arc, Mutex};

#[derive(Resource, Default)]
pub(super) struct Receivers {
    pub(super) geometry: Option<Geometry>,
    pub(super) edge_certified: bool,
}

#[derive(Resource, Default)]
pub(crate) struct EarlyC3 {
    enabled: bool,
    cull: bool,
    pub(crate) region: Option<(DirectionalShadowView, Arc<dyn ShadowReceiverRegion>)>,
    pub(crate) applied: bool,
    pub(crate) rejected_bounds: usize,
}

#[derive(Resource, Clone, Default)]
struct Physical(Arc<Mutex<Option<(u32, u32, u32)>>>);

impl Physical {
    fn covers(&self, frame: u32, edge: usize, layers: usize) -> bool {
        self.0
            .lock()
            .unwrap()
            .is_some_and(|(published, active_edge, maps)| {
                published == frame && active_edge as usize == edge && layers <= maps as usize
            })
    }
}

fn publish_physical(frame: Res<FrameCount>, targets: Res<StockShadowTargets>, out: Res<Physical>) {
    *out.0.lock().unwrap() = targets
        .directional_capacity()
        .map(|(edge, maps)| (frame.0, edge, maps));
}

pub(super) fn install(app: &mut App, cull: bool, early: bool) {
    let physical = Physical::default();
    app.insert_resource(physical.clone())
        .init_resource::<Receivers>()
        .insert_resource(EarlyC3 {
            enabled: early,
            cull,
            ..default()
        })
        .add_systems(
            PostUpdate,
            prepare
                .in_set(PrepareShadowCasterCuts)
                .after(bevy::light::SimulationLightSystems::AssignLightsToClusters)
                .before(crate::stream::shadow_visibility::publish),
        );
    app.sub_app_mut(RenderApp)
        .insert_resource(physical)
        .add_systems(RenderStartup, |out: Res<Physical>| {
            *out.0.lock().unwrap() = None
        })
        .add_systems(
            Render,
            publish_physical
                .in_set(RenderSystems::CreateViews)
                .after(prepare_lights),
        );
}

type Direct = (With<NoIndirectDrawing>, Without<OcclusionCulling>);

#[derive(SystemParam)]
struct PhysicalInputs<'w, 's> {
    capacity: Res<'w, Physical>,
    frame: Res<'w, FrameCount>,
    spots: Query<'w, 's, &'static SpotLight>,
    suns: Query<'w, 's, (&'static DirectionalLight, &'static CascadeShadowConfig)>,
}

impl PhysicalInputs<'_, '_> {
    fn covers(&self, edge: usize) -> bool {
        // Upper bound on the maximal per-eye directional layers plus the shared spots.
        // prepare_lights clamps both to device limits. Counting all enabled lights
        // is conservative when masks, visibility or cascade limits reduce demand.
        let mut layers = self
            .spots
            .iter()
            .filter(|light| light.shadow_maps_enabled)
            .count();
        for (sun, config) in &self.suns {
            if sun.shadow_maps_enabled {
                layers = layers.saturating_add(config.bounds.len());
            }
        }
        // Last increments FrameCount before extraction. At PostUpdate equality
        // authenticates the immediately preceding render after it prepared lights.
        // If pipelined rendering has not reached that point, use complete visibility.
        self.capacity.covers(self.frame.0, edge, layers)
    }
}

#[expect(
    clippy::type_complexity,
    clippy::too_many_arguments,
    reason = "The authority binds current app-owned camera, sun, raster and consumer state"
)]
fn prepare(
    mut state: ResMut<Receivers>,
    mut early: ResMut<EarlyC3>,
    physical: PhysicalInputs,
    surface: Option<Res<Surface>>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    map: Res<DirectionalLightShadowMap>,
    lighting: Option<Res<crate::config::lighting::LightingSettings>>,
    windows: Query<Entity, With<PrimaryWindow>>,
    cameras: Query<
        (
            &Camera,
            &RenderTarget,
            &Projection,
            Option<&ShadowFilteringMethod>,
            Option<&TemporalJitter>,
            Option<&MainPassResolutionOverride>,
        ),
        (With<crate::render::MainEye>, Direct),
    >,
    mut lights: Query<
        (
            &DirectionalLight,
            &GlobalTransform,
            &CascadeShadowConfig,
            &mut Cascades,
        ),
        Without<OcclusionCulling>,
    >,
    #[cfg(feature = "dlaa")] dlss: Query<&bevy::anti_alias::dlss::Dlss>,
) {
    early.applied = false;
    early.rejected_bounds = 0;
    early.region = None;
    state.edge_certified = false;
    state.geometry = (|| {
        let camera = surface?.main_camera;
        let sun = stream.exterior_sun(&pilot.space)?;
        let (view, target, projection, filter, jitter, resolution) = cameras.get(camera).ok()?;
        let (light, sun_transform, config, mut cascades) = lights.get_mut(sun).ok()?;
        if cascades.is_shared(camera, 3) {
            return None;
        }
        let guard = cascades
            .cascades
            .get(&camera)?
            .get(3)?
            .receiver_guard_texels;
        if guard > 0. && !early.cull {
            // A diagnostic-only installation has no caster cut to certify or replay.
            return None;
        }
        let mut geometry = view_geometry(
            camera,
            sun,
            view,
            projection,
            filter,
            light,
            sun_transform,
            config,
            &cascades,
            &map,
        )?;
        let window = windows.single().ok()?;
        let native_eye = matches!(target.normalize(Some(window)), Some(NormalizedRenderTarget::Window(w)) if w.entity() == window)
            && view.viewport.is_none()
            && geometry.owner.viewport.min_element() != 0
            && resolution.is_none();
        // Locked dlss_wgpu 6.0 enforces identical min/optimal/max DLAA and
        // output resolutions. Its eight Halton offsets are within half a pixel,
        // including the first render and a newly created context after resize.
        #[cfg(feature = "dlaa")]
        let native_jitter = match dlss.get(camera) {
            Ok(aa) => aa.perf_quality_mode == bevy::anti_alias::dlss::DlssPerfQualityMode::Dlaa,
            Err(_) => jitter.is_none(),
        };
        #[cfg(not(feature = "dlaa"))]
        let native_jitter = jitter.is_none();
        state.edge_certified = native_eye
            && native_jitter
            && physical.covers(map.size)
            && bevy::light::shadow_spatial::fixed_directional_shadow_filter(light);
        let surface_only = lighting.is_none_or(|settings| !settings.volumetric_fog.enabled);
        let owner = DirectionalShadowView { camera, light: sun };
        if guard > 0. {
            if !state.edge_certified || !surface_only {
                return None;
            }
            let region = Arc::new(footprint::guarded_receivers(&geometry, guard)?);
            // The exact same immutable cut accompanies the physical producer into extraction,
            // even if no complete room BVH is published and filtering runs in the render app.
            cascades
                .cascades
                .get_mut(&camera)?
                .get_mut(3)?
                .caster_receiver_region = Some(region.clone());
            geometry.caster_receiver_region = Some(region.clone());
            if early.enabled {
                early.region = Some((owner, region));
            }
        } else if early.enabled && state.edge_certified && surface_only {
            early.region = footprint::ordinary_receivers(&geometry)
                .map(|region| (owner, Arc::new(region) as Arc<dyn ShadowReceiverRegion>));
        }
        Some(geometry)
    })();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_authority_needs_prior_render_capacity_for_all_current_layers() {
        let physical = Physical::default();
        assert!(!physical.covers(0, 2048, 4));
        *physical.0.lock().unwrap() = Some((17, 2048, 5));
        assert!(physical.covers(17, 2048, 4));
        assert!(!physical.covers(18, 2048, 4));
        assert!(!physical.covers(17, 2048, 6));
        assert!(!physical.covers(17, 4096, 4));
        *physical.0.lock().unwrap() = None;
        assert!(!physical.covers(17, 2048, 4));
    }
}
