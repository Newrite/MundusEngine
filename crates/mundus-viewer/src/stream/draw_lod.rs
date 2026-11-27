use crate::geometry::{
    ForestDistanceBands, MainDetailLod, MainVisualLods, MeshStream, SpatialLods, Tier, handle_text,
};
use bevy::{
    camera::primitives::Aabb,
    pbr::{StaticColorLod, StaticColorLods},
    prelude::*,
};
use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::Path,
};

use super::{DrawAsset, PlacementDemand, PlacementIndex};

/// One mesh slot's confirmed choices, shared by every placement page in a
/// binding pass. Its view-local policy is applied separately by each draw.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct DrawLodSelection {
    pub spatial: SpatialLods,
    pub main_detail: Option<MainDetailLod>,
    pub main_visual: Option<MainVisualLods>,
}

impl DrawLodSelection {
    pub(super) fn new(geometry: &MeshStream, slot: usize) -> Self {
        let spatial = geometry.spatial_lods(slot);
        let main_visual = geometry.main_visual_lods(&spatial);
        Self {
            spatial,
            main_detail: geometry.main_detail_lod(slot),
            main_visual,
        }
    }
}

pub(super) struct ForestSingletonLods {
    draws: Box<[ForestSingleton]>,
    previous: Option<ForestSingletonBinding>,
    savings: u64,
}

struct ForestSingleton {
    draw: usize,
    ordinal: usize,
    alternative: Option<(AssetId<Mesh>, AssetId<Mesh>)>,
}

#[derive(PartialEq)]
struct ForestSingletonBinding {
    source: Tier,
    mesh: AssetId<Mesh>,
    visual: Option<MainVisualLods>,
    middle: Option<MainDetailLod>,
    eye: Option<bevy::math::DVec3>,
    translation_margin: f64,
}

impl ForestSingletonLods {
    pub(super) fn new(draws: impl Iterator<Item = (usize, usize)>) -> Option<Box<Self>> {
        let mut draws: Vec<_> = draws
            .map(|(draw, ordinal)| ForestSingleton {
                draw,
                ordinal,
                alternative: None,
            })
            .collect();
        if draws.is_empty() {
            return None;
        }
        draws.sort_unstable_by_key(|singleton| singleton.draw);
        Some(Box::new(Self {
            draws: draws.into_boxed_slice(),
            previous: None,
            savings: 0,
        }))
    }

    pub(super) fn invalidate(&mut self) {
        self.previous = None;
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Shared page draw and view bindings"
    )]
    pub(super) fn bind(
        &mut self,
        selection: &DrawLodSelection,
        source: Tier,
        mesh: AssetId<Mesh>,
        bands: ForestDistanceBands,
        main: bool,
        remaining: Option<&[usize]>,
        assets: &[DrawAsset],
        index: &PlacementIndex,
        geometry: &MeshStream,
        projected: &PlacementDemand,
        commands: &mut Commands,
        translation_margin: f64,
    ) -> (usize, Option<(Tier, u64)>) {
        let choices = &selection.spatial;
        let middle = main.then_some(selection.main_detail).flatten();
        let visual = main.then_some(selection.main_visual).flatten();
        let eye = main.then(|| projected.main_eye_position()).flatten();
        let binding = ForestSingletonBinding {
            source,
            mesh,
            visual,
            middle,
            eye,
            translation_margin,
        };
        let mut visits = 0;
        if self.previous.as_ref() != Some(&binding) {
            let mut savings = 0u64;
            let mut select = |singleton: &mut ForestSingleton| {
                visits += usize::from(main);
                let (entity, _, material) = assets[singleton.draw];
                let bounds = index.subject(singleton.ordinal).bounds.world_bounds();
                let (replacement, work) = visual.zip(eye).map_or((None, 0), |(visual, eye)| {
                    let level = bands.level_with_motion(eye, bounds, translation_margin);
                    geometry.main_forest_choice(visual, choices, middle, source, level, 1)
                });
                savings = savings.saturating_add(work);
                let next = replacement.map(|target| (mesh, target));
                if next != singleton.alternative {
                    let mut commands = commands.entity(entity);
                    if let Some((source, target)) = next {
                        commands.insert(bevy::pbr::MainViewMeshLod::for_singleton(
                            source, target, material,
                        ));
                    } else {
                        commands.remove::<bevy::pbr::MainViewMeshLod>();
                    }
                    singleton.alternative = next;
                }
            };
            if let Some(remaining) = remaining {
                for &draw in remaining {
                    if let Ok(index) = self.draws.binary_search_by_key(&draw, |single| single.draw)
                    {
                        select(&mut self.draws[index]);
                    }
                }
            } else {
                for singleton in self.draws.iter_mut() {
                    select(singleton);
                }
            }
            self.previous = Some(binding);
            self.savings = savings;
        }
        (visits, middle.map(|middle| (middle.tier, self.savings)))
    }
}

pub(super) struct SpatialDraw {
    pub bounds: [Vec3; 2],
    pub widths: Vec3,
    pub diameter: f64,
    pub pixels: u32,
    pub color_visible: bool,
    pub main_in_crop: bool,
    pub main_pixels: u32,
    pub main_forest_lod: u8,
    pub members: Vec<usize>,
    pub main_detail: Option<AssetId<Mesh>>,
    color_lod: Option<StaticColorLod>,
}

impl SpatialDraw {
    pub fn new(bounds: Aabb, widths: Vec3, count: u32) -> Self {
        let mut draw = Self {
            bounds: [Vec3::ZERO; 2],
            widths: Vec3::ZERO,
            diameter: 0.0,
            pixels: 0,
            color_visible: false,
            main_in_crop: false,
            main_pixels: 0,
            main_forest_lod: 0,
            members: Vec::with_capacity(count as usize),
            main_detail: None,
            color_lod: None,
        };
        draw.update_bounds(bounds, widths);
        draw
    }

    pub(super) fn update_bounds(&mut self, bounds: Aabb, widths: Vec3) {
        let center = Vec3::from(bounds.center);
        let half = Vec3::from(bounds.half_extents);
        self.bounds = [
            Vec3::from_array((center - half).to_array().map(f32::next_down)),
            Vec3::from_array((center + half).to_array().map(f32::next_up)),
        ];
        self.widths = widths;
        self.diameter = widths.as_dvec3().length();
    }

    pub(super) fn select_color(
        &mut self,
        entity: Entity,
        selection: Option<StaticColorLod>,
        color_lods: &mut StaticColorLods,
    ) -> bool {
        if self.color_lod == selection {
            return false;
        }
        self.color_lod = selection;
        color_lods.set(entity, selection);
        true
    }

    pub(super) fn held_color_mesh(&self, source: AssetId<Mesh>) -> Option<AssetId<Mesh>> {
        self.color_lod
            .filter(|lod| lod.source == source)
            .map(|lod| lod.mesh)
    }

    pub(super) fn selected_color(&self) -> Option<StaticColorLod> {
        self.color_lod
    }
}

/// A bind is a Mesh3d replacement on a stable draw. A release invalidates every
/// draw under that root, including when the same space is subsequently reopened.
pub(super) struct DrawLodTrace {
    out: BufWriter<File>,
    pub releases: Vec<(String, Entity)>,
}

impl DrawLodTrace {
    pub fn new(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let mut out = BufWriter::new(File::create(dir.join("mesh-draw-lods.csv"))?);
        writeln!(
            out,
            "frame,event,space,root,draw,mesh,lod,mesh_handle,instances"
        )?;
        Ok(Self {
            out,
            releases: Vec::new(),
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "One physical binding event with its room and draw identity"
    )]
    pub fn bind(
        &mut self,
        geometry: &MeshStream,
        space: &str,
        root: Entity,
        draw: usize,
        slot: usize,
        level: usize,
        id: AssetId<Mesh>,
        count: usize,
    ) -> io::Result<()> {
        writeln!(
            self.out,
            "{},bind,{},{},{},{},{},{},{}",
            geometry.frame(),
            space,
            root.to_bits(),
            draw,
            geometry.asset_name(slot),
            level,
            handle_text(id),
            count
        )
    }

    pub fn release(&mut self, frame: u64) -> io::Result<()> {
        for (space, root) in self.releases.drain(..) {
            writeln!(self.out, "{frame},release,{space},{},,,,,", root.to_bits())?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if !self.out.buffer().is_empty() {
            self.out.flush()?;
        }
        Ok(())
    }
}
