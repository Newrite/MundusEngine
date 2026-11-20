use super::{PlacementIndex, Stream};
use crate::{Pilot, render::Surface, texture::TextureView, transform};
use bevy::{prelude::*, window::PrimaryWindow};
use std::collections::HashMap;

/// One high-water mark per view. Mesh presence at zero pixels pins the room's coarse tier.
#[derive(Default)]
pub(crate) struct ViewPixels {
    pub main: Option<u32>,
    pub portal: Option<u32>,
}

impl ViewPixels {
    fn get(&self, main: bool) -> u32 {
        (if main { self.main } else { self.portal }).unwrap_or_default()
    }

    fn add(&mut self, main: bool, pixels: u32) {
        let field = if main {
            &mut self.main
        } else {
            &mut self.portal
        };
        *field = Some(field.unwrap_or_default().max(pixels));
    }
}

#[derive(Resource, Default)]
pub(crate) struct PlacementDemand {
    pub textures: HashMap<usize, ViewPixels>,
    pub meshes: HashMap<usize, ViewPixels>,
    previous: DemandInputs,
}

#[derive(Default)]
struct DemandInputs {
    placement_revision: u64,
    main_space: String,
    main: Option<TextureView>,
    portal_space: String,
    portal: Option<TextureView>,
    active: bool,
}

impl DemandInputs {
    fn update(
        &mut self,
        placement_revision: u64,
        main_space: &str,
        main: &TextureView,
        portal: Option<(&str, &TextureView)>,
        active: bool,
    ) -> bool {
        let (portal_space, portal_view) = portal.unzip();
        let portal_space = portal_space.unwrap_or_default();
        if self.placement_revision == placement_revision
            && self.active == active
            && self.main_space == main_space
            && self.portal_space == portal_space
            && self.main.as_ref() == Some(main)
            && self.portal.as_ref() == portal_view
        {
            return false;
        }
        self.placement_revision = placement_revision;
        self.active = active;
        main_space.clone_into(&mut self.main_space);
        portal_space.clone_into(&mut self.portal_space);
        self.main = Some(main.clone());
        self.portal = portal_view.cloned();
        true
    }
}

impl PlacementDemand {
    pub(crate) fn evaluated_for(&self, stream: &Stream, space: &str) -> bool {
        self.previous.main.is_some()
            && self.previous.main_space == space
            && self.previous.placement_revision == stream.placement_revision
            && stream.resident.contains_key(space)
    }

    fn project(&mut self, index: &PlacementIndex, view: &TextureView, main: bool, meshes: bool) {
        let volume = view.culling_volume();
        for group in &index.groups {
            let mesh = group.mesh.filter(|_| meshes);
            let texture_floor = group
                .texture
                .map(|s| self.textures.get(&s).map_or(0, |p| p.get(main)));
            let mesh_floor = mesh.map(|s| self.meshes.get(&s).map_or(0, |p| p.get(main)));
            let Some(floor) = texture_floor.into_iter().chain(mesh_floor).min() else {
                continue;
            };
            let pixels = index.maximum(group, volume.as_ref(), floor, |bounds| view.pixels(bounds));
            if pixels == floor {
                continue;
            }
            if let Some(slot) = group.texture {
                self.textures.entry(slot).or_default().add(main, pixels);
            }
            if let Some(slot) = mesh {
                self.meshes.entry(slot).or_default().add(main, pixels);
            }
        }
    }

    #[cfg(test)]
    fn project_compact4(
        &mut self,
        index: &super::spatial::compact4::PlacementIndex,
        view: &TextureView,
        main: bool,
        meshes: bool,
    ) {
        let volume = view.culling_volume();
        for group in &index.groups {
            let mesh = group.mesh.filter(|_| meshes);
            let texture_floor = group
                .texture
                .map(|s| self.textures.get(&s).map_or(0, |p| p.get(main)));
            let mesh_floor = mesh.map(|s| self.meshes.get(&s).map_or(0, |p| p.get(main)));
            let Some(floor) = texture_floor.into_iter().chain(mesh_floor).min() else {
                continue;
            };
            let pixels = index.maximum(group, volume.as_ref(), floor, |bounds| view.pixels(bounds));
            if pixels == floor {
                continue;
            }
            if let Some(slot) = group.texture {
                self.textures.entry(slot).or_default().add(main, pixels);
            }
            if let Some(slot) = mesh {
                self.meshes.entry(slot).or_default().add(main, pixels);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn replay_main(&mut self, index: &PlacementIndex, view: &TextureView) {
        self.textures.clear();
        self.meshes.clear();
        for slot in index.groups.iter().filter_map(|g| g.mesh) {
            self.meshes.entry(slot).or_default().add(true, 0);
        }
        self.project(index, view, true, true);
    }

    #[cfg(test)]
    pub(super) fn replay_compact4(
        &mut self,
        index: &super::spatial::compact4::PlacementIndex,
        view: &TextureView,
    ) {
        self.textures.clear();
        self.meshes.clear();
        for slot in index.groups.iter().filter_map(|g| g.mesh) {
            self.meshes.entry(slot).or_default().add(true, 0);
        }
        self.project_compact4(index, view, true, true);
    }

    pub(super) fn collect(
        &mut self,
        stream: &Stream,
        main_space: &str,
        main: &TextureView,
        portal: Option<(&str, &TextureView)>,
        active: bool,
    ) -> bool {
        if !self
            .previous
            .update(stream.placement_revision, main_space, main, portal, active)
        {
            return false;
        }
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.update.placement_demand.rebuild").entered();
        self.textures.clear();
        self.meshes.clear();
        for (space, room) in &stream.resident {
            let is_main = space == main_space;
            for &slot in room.mesh_groups.keys() {
                self.meshes.entry(slot).or_default().add(is_main, 0);
            }
            if is_main {
                self.project(&room.index, main, true, true);
            }
            if let Some((target, view)) = portal
                && target == space
            {
                if view.prefetch {
                    for &slot in &room.texture_slots {
                        self.textures.entry(slot).or_default().add(false, 1);
                    }
                } else {
                    self.project(&room.index, view, false, active && !is_main);
                }
            }
        }
        true
    }
}

pub(crate) fn update_placement_demand(
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    surface: Res<Surface>,
    window: Single<&Window, With<PrimaryWindow>>,
    mut demand: ResMut<PlacementDemand>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.placement_demand").entered();
    let main = TextureView::main(transform(pilot.pose), window.physical_size());
    let portal = surface
        .texture_view
        .as_ref()
        .map(|(name, view)| (name.as_str(), view));
    demand.collect(&stream, &pilot.space, &main, portal, surface.active);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{portal::Candidate, stream::PlacementSubject, texture::SubjectBounds};
    use mundus_world::{Portal, PortalEndpoint, Pose, Primitive};

    #[test]
    fn repeated_and_optional_slots_match_independent_per_view_maxima() {
        let mut subjects = Vec::new();
        for i in 0..4096usize {
            let texture = [None, Some(1), Some(1), Some(2), None][i % 5];
            let mesh = [Some(3), Some(3), None, Some(4), None, Some(4), Some(5)][i % 7];
            let x = (i * 17 % 83) as f32 - 41.0;
            let z = (i * 11 % 103) as f32 - 75.0;
            let pose = Transform::from_xyz(x, (i % 23) as f32 - 12.0, z)
                .with_rotation(Quat::from_rotation_y(z * 0.13));
            let size = if i % 7 == 0 {
                [0.01, 0.04, 18.0]
            } else {
                [2.0, 1.0, 2.2]
            };
            let bounds = SubjectBounds::new(pose, Primitive::Box { size });
            subjects.push(PlacementSubject {
                texture,
                mesh,
                bounds,
            });
        }
        let original: Vec<_> = subjects
            .iter()
            .map(|s| (s.texture, s.mesh, s.bounds))
            .collect();
        let index = PlacementIndex::new(subjects);
        let main = TextureView::main(Transform::from_xyz(1., 1., 1.), UVec2::new(900, 600));
        let endpoint = |name: &str, translation, angle| PortalEndpoint {
            space: name.into(),
            pose: Pose {
                translation,
                rotation: Quat::from_rotation_y(angle).to_array(),
            },
        };
        let gate = Portal {
            id: "window".into(),
            a: endpoint("a", [0., 0., -3.], 0.4),
            b: endpoint("b", [0., -0.8, -10.], 0.9),
            half_size: [0.9, 0.6],
            frame_half_size: [1.0, 1.0],
        };
        let portal = main
            .portal(
                &Candidate {
                    portal: &gate,
                    source: &gate.a,
                    target: &gate.b,
                    visible: true,
                    demand: true,
                },
                Transform::from_xyz(0.5, 1.5, 0.0).with_rotation(Quat::from_rotation_y(-0.3)),
            )
            .unwrap();
        for portal_meshes in [false, true] {
            let mut demand = PlacementDemand::default();
            let mut textures = HashMap::new();
            let mut meshes = HashMap::new();
            for (view, is_main, include_mesh) in
                [(&main, true, true), (&portal, false, portal_meshes)]
            {
                demand.project(&index, view, is_main, include_mesh);
                for &(texture, mesh, ref bounds) in &original {
                    if let Some(pixels) = view.pixels(bounds) {
                        if let Some(t) = texture {
                            let value = textures.entry((t, is_main)).or_insert(0u32);
                            *value = (*value).max(pixels);
                        }
                        if include_mesh && let Some(m) = mesh {
                            let value = meshes.entry((m, is_main)).or_insert(0u32);
                            *value = (*value).max(pixels);
                        }
                    }
                }
            }
            for (actual, expected) in [(&demand.textures, textures), (&demand.meshes, meshes)] {
                let pairs: HashMap<_, _> = actual
                    .iter()
                    .flat_map(|(&slot, value)| {
                        [(true, value.main), (false, value.portal)]
                            .into_iter()
                            .filter_map(move |(main, pixels)| Some(((slot, main), pixels?)))
                    })
                    .collect();
                assert_eq!(pairs, expected);
            }
        }
    }
}
