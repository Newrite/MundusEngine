//! One selected authored spot. The stream stores the exact spawned entity on its room.
use super::Runtime;
use crate::{Pilot, environment::AuthoredShadows, stream::Stream};
use bevy::{
    app::AppExit, camera::visibility::RenderLayers, ecs::system::SystemParam,
    light::SpotLightTexture, prelude::*, render::Extract,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Sample {
    pub root: Entity,
    pub light: Entity,
    // Position/inverse range squared, forward/cone scale, linear candela/cone offset.
    pub params: [[f32; 4]; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum State {
    Absent,
    Unavailable,
    Ready(Sample),
}

impl State {
    pub fn selection(self) -> (bool, Option<Sample>) {
        match self {
            Self::Absent => (true, None),
            Self::Unavailable => (false, None),
            Self::Ready(sample) => (true, Some(sample)),
        }
    }
}

#[derive(SystemParam)]
pub(super) struct Sources<'w, 's> {
    stream: Res<'w, Stream>,
    roots: Query<
        'w,
        's,
        (
            &'static Transform,
            &'static GlobalTransform,
            &'static Visibility,
        ),
        Without<ChildOf>,
    >,
    spots: Query<
        'w,
        's,
        (
            &'static SpotLight,
            &'static AuthoredShadows,
            &'static Transform,
            &'static GlobalTransform,
            &'static ChildOf,
            &'static RenderLayers,
            &'static Visibility,
            Has<SpotLightTexture>,
        ),
    >,
}

impl Sources<'_, '_> {
    fn state(&self, space: &str) -> State {
        match self.stream.room_ray_spot(space) {
            None => State::Absent,
            Some((root, entity)) => (|| {
                let (root_pose, root_world, root_visibility) = self.roots.get(root).ok()?;
                let (light, shadows, pose, world, parent, layers, visibility, texture) =
                    self.spots.get(entity).ok()?;
                if parent.parent() != root
                    || layers != &self.stream.layers(space)
                    || *root_pose != Transform::IDENTITY
                    || *root_world != GlobalTransform::IDENTITY
                    || *world != GlobalTransform::from(*pose)
                {
                    return None;
                }
                if !source_visible(*root_visibility, *visibility) || light.intensity == 0. {
                    return Some(State::Absent);
                }
                parameters(light, shadows.0, pose, world, texture).map(|params| {
                    State::Ready(Sample {
                        root,
                        light: entity,
                        params,
                    })
                })
            })()
            .unwrap_or(State::Unavailable),
        }
    }
}

// The render extractor sees the final main-world light and propagated pose. A
// late mutation after the app's build gate also retires this physical binding.
pub(super) fn verify_extracted(
    sources: Extract<Sources>,
    pilot: Extract<Res<Pilot>>,
    rt: Extract<Res<Runtime>>,
    published: Extract<Res<super::Published>>,
) {
    if let Some(owner) = rt.owner.as_ref()
        && sources.state(&pilot.space).selection() != (true, owner.spot)
    {
        published.reject(rt.serial);
    }
}

pub(super) fn track(mut rt: ResMut<Runtime>, pilot: Res<Pilot>, sources: Sources) {
    let next = sources.state(&pilot.space);
    if rt.spot != next {
        info!(
            "ray_irradiance spot_source space={} id={:?} state={next:?}",
            pilot.space, rt.settings.local_spot_id
        );
        rt.spot = next;
    }
}

fn source_visible(root: Visibility, child: Visibility) -> bool {
    match child {
        Visibility::Inherited => root != Visibility::Hidden,
        Visibility::Hidden => false,
        Visibility::Visible => true,
    }
}

fn parameters(
    light: &SpotLight,
    authored_shadows: bool,
    pose: &Transform,
    world: &GlobalTransform,
    texture: bool,
) -> Option<[[f32; 4]; 3]> {
    if !light.intensity.is_finite()
        || texture
        || !authored_shadows
        || light.radius != 0.
        || pose.scale != Vec3::ONE
        || !(light.range * light.range).is_finite()
        || light.range < 0.01
        || light.intensity < 0.
        || !(0. ..std::f32::consts::FRAC_PI_2).contains(&light.outer_angle)
        || !(0. ..light.outer_angle).contains(&light.inner_angle)
    {
        return None;
    }
    let rgb = light.color.to_linear();
    let candela =
        Vec3::new(rgb.red, rgb.green, rgb.blue) * (light.intensity / (4. * std::f32::consts::PI));
    let outer = light.outer_angle.cos();
    let scale = 1. / (light.inner_angle.cos() - outer).max(1e-4);
    let params = [
        world
            .translation()
            .extend(1. / (light.range * light.range))
            .to_array(),
        (*world.forward()).extend(scale).to_array(),
        candela.extend(-outer * scale).to_array(),
    ];
    (params.iter().flatten().all(|v| v.is_finite()) && candela.min_element() >= 0.)
        .then_some(params)
}

// The optional native witness edits the real admitted SpotLight on the existing
// room entity. Each stage waits for the exact visible generation and all eight
// registered inside/outside HDR pairs before issuing the next mutation.
#[derive(Resource)]
struct SourceProbe {
    stage: u8,
    previous: Option<u64>,
    original: Option<(Sample, f32)>,
    started: std::time::Instant,
}

pub fn install_probe(app: &mut App, settings: &super::Settings) {
    let phases = crate::render::viewport_depth::HdrPhases::new(
        settings.receiver.unwrap().hdr_capture_phase_count.unwrap(),
    );
    app.sub_app_mut(bevy::render::RenderApp)
        .insert_resource(phases.clone());
    app.insert_resource(phases)
        .insert_resource(SourceProbe {
            stage: 0,
            previous: None,
            original: None,
            started: std::time::Instant::now(),
        })
        .add_systems(Update, source_probe);
}

fn source_probe(
    mut probe: ResMut<SourceProbe>,
    rt: Res<Runtime>,
    pubn: Res<super::Published>,
    phases: Res<crate::render::viewport_depth::HdrPhases>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    mut lights: Query<&mut SpotLight>,
    mut exit: MessageWriter<AppExit>,
) {
    if probe.started.elapsed().as_secs() > 90 {
        error!("spot source proof timed out at stage {}", probe.stage);
        exit.write(AppExit::error());
        return;
    }
    if let Some(prev) = probe.previous
        && !pubn.rejected(prev)
    {
        error!("spot source mutation retained prior generation {prev}");
        exit.write(AppExit::error());
        return;
    }
    let Some(generation) = pubn.bound_generation().filter(|g| phases.ready(*g)) else {
        return;
    };
    let Some(volume) = pubn.volume.as_ref() else {
        return;
    };
    let Some((root, entity)) = stream.room_ray_spot(&pilot.space) else {
        return;
    };
    let Ok(mut light) = lights.get_mut(entity) else {
        return;
    };
    let source = volume.owner.spot;
    let wanted = match probe.stage {
        0 => source.is_some_and(|s| s.root == root && s.light == entity && light.intensity > 0.),
        1 => source.is_none() && light.intensity == 0.,
        _ => probe
            .original
            .is_some_and(|(s, lumens)| source == Some(s) && light.intensity == lumens),
    };
    if !wanted || rt.spot.selection() != (true, source) || generation != rt.serial {
        error!("spot source proof received a different extracted light or generation");
        exit.write(AppExit::error());
        return;
    }
    info!(
        "ray_spot sample stage={} generation={generation} root={root:?} light={entity:?} lumens={} previous={:?} room_revision={}",
        probe.stage, light.intensity, probe.previous, volume.owner.revision
    );
    let issued_us = phases.elapsed_us();
    match probe.stage {
        0 => {
            probe.original = Some((source.unwrap(), light.intensity));
            light.intensity = 0.;
        }
        1 => {
            light.intensity = probe.original.unwrap().1;
        }
        _ => {
            exit.write(AppExit::Success);
            return;
        }
    }
    info!(
        "ray_spot change previous={generation} next_stage={} issued_us={issued_us}",
        probe.stage + 1
    );
    probe.previous = Some(generation);
    probe.stage += 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicitly_visible_source_overrides_the_room_parent() {
        assert!(source_visible(Visibility::Hidden, Visibility::Visible));
        assert!(!source_visible(Visibility::Hidden, Visibility::Inherited));
        assert!(!source_visible(Visibility::Visible, Visibility::Hidden));
        assert!(source_visible(Visibility::Inherited, Visibility::Inherited));
    }

    #[test]
    fn raster_spot_edits_change_the_certified_uniform_and_reject_unsupported_sources() {
        let mut light = SpotLight {
            color: Color::srgb(1., 0.5, 0.),
            intensity: 4. * std::f32::consts::PI,
            range: 2.,
            inner_angle: 0.2,
            outer_angle: 0.5,
            shadow_maps_enabled: true,
            ..default()
        };
        let pose = Transform::from_xyz(1., 2., 3.).looking_to(Vec3::X, Vec3::Y);
        let world = GlobalTransform::from(pose);
        let initial = parameters(&light, true, &pose, &world, false).unwrap();
        assert_eq!(initial[0], [1., 2., 3., 0.25]);
        assert!(
            (initial[1][0] - 1.).abs() < 1e-5 && initial[1][1..3].iter().all(|x| x.abs() < 1e-5)
        );
        assert!(
            (initial[2][1] - 0.21404114).abs() < 1e-5 && initial[2][0] == 1. && initial[2][2] == 0.
        );
        light.intensity *= 2.;
        assert_ne!(
            initial,
            parameters(&light, true, &pose, &world, false).unwrap()
        );
        light.intensity *= 0.5;
        assert_eq!(
            Some(initial),
            parameters(&light, true, &pose, &world, false)
        );
        assert_eq!(None, parameters(&light, true, &pose, &world, true));
        light.shadow_maps_enabled = false;
        assert_eq!(
            Some(initial),
            parameters(&light, true, &pose, &world, false)
        );
        assert_eq!(None, parameters(&light, false, &pose, &world, false));
        light.radius = 0.1;
        assert_eq!(None, parameters(&light, true, &pose, &world, false));
        assert_ne!(State::Absent.selection(), State::Unavailable.selection());
    }
}
