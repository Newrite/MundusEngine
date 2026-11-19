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
}

impl PlacementDemand {
    fn project(&mut self, index: &PlacementIndex, view: &TextureView, main: bool, meshes: bool) {
        index.for_each_projected(view, |subject, pixels| {
            if let Some(slot) = subject.texture {
                self.textures.entry(slot).or_default().add(main, pixels);
            }
            if meshes && let Some(slot) = subject.mesh {
                self.meshes.entry(slot).or_default().add(main, pixels);
            }
        });
    }

    pub(super) fn collect(
        &mut self,
        stream: &Stream,
        main_space: &str,
        main: &TextureView,
        portal: Option<(&str, &TextureView)>,
        active: bool,
    ) {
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
