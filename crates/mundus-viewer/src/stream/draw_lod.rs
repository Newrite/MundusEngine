use crate::geometry::{MeshStream, handle_text};
use bevy::{camera::primitives::Aabb, prelude::*};
use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::Path,
};

pub(super) struct PlanarPoses {
    pub identity: std::sync::Weak<[bevy::math::Affine3A]>,
    pub max_scale: f64,
}

impl PlanarPoses {
    pub fn new(instances: &bevy::pbr::StaticMeshInstances) -> Self {
        Self {
            identity: instances.pose_lifetime(),
            max_scale: instances.max_scale(),
        }
    }
}

pub(super) struct SpatialDraw {
    pub bounds: [Vec3; 2],
    pub widths: Vec3,
    pub diameter: f64,
    pub pixels: u32,
    pub main_pixels: u32,
    pub main_forest_lod: u8,
    pub members: Vec<usize>,
    pub poses: std::sync::Weak<[bevy::math::Affine3A]>,
    pub main_detail: Option<AssetId<Mesh>>,
}

impl SpatialDraw {
    pub fn new(
        bounds: Aabb,
        widths: Vec3,
        count: u32,
        poses: std::sync::Weak<[bevy::math::Affine3A]>,
    ) -> Self {
        let center = Vec3::from(bounds.center);
        let half = Vec3::from(bounds.half_extents);
        Self {
            bounds: [
                Vec3::from_array((center - half).to_array().map(f32::next_down)),
                Vec3::from_array((center + half).to_array().map(f32::next_up)),
            ],
            widths,
            diameter: widths.as_dvec3().length(),
            pixels: 0,
            main_pixels: 0,
            main_forest_lod: 0,
            members: Vec::with_capacity(count as usize),
            poses,
            main_detail: None,
        }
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
