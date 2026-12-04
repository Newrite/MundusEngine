//! Exact rigid shadow vertex inputs and outward affine geometry bounds.

use super::tile_payload::CasterGeometry;
use bevy::math::{Affine3A, DVec3, Quat, Vec3};
use mundus_world::{BaseGeometry, Bounds, NativeWorld, Pose, Primitive};

#[derive(Clone, Copy)]
pub struct CasterBounds {
    pub low: [f32; 3],
    pub high: [f32; 3],
}

pub struct CasterInstance {
    pub affine: [[f32; 4]; 3],
    pub bounds: CasterBounds,
}

pub fn local_caster_bounds(world: &NativeWorld, geometry: CasterGeometry) -> Option<Bounds> {
    let extent = match geometry {
        CasterGeometry::Mesh(slot) => return Some(world.meshes().get(slot)?.bounds),
        CasterGeometry::Primitive(slot) => {
            let BaseGeometry::Primitive { primitive } = world.render_bases().get(slot)?.geometry
            else {
                return None;
            };
            match primitive {
                Primitive::Box { size } => Vec3::from_array(size) * 0.5,
                Primitive::Sphere { radius } => Vec3::splat(radius),
                Primitive::Cylinder { radius, height } => Vec3::new(radius, height * 0.5, radius),
            }
        }
    };
    Some(Bounds {
        min: (-extent).to_array(),
        max: extent.to_array(),
    })
}

pub fn caster_instance(local: Bounds, pose: Pose) -> Option<CasterInstance> {
    // Match the placement stream's f32 affine. Its source is the unmodified
    // authored pose of the validated rigid placement.
    let rigid = Affine3A::from_rotation_translation(
        Quat::from_array(pose.rotation),
        Vec3::from_array(pose.translation),
    );
    let t = rigid.translation.as_dvec3();
    let mut low = t;
    let mut high = t;
    let mut magnitude = t.abs();
    let columns = [
        rigid.matrix3.x_axis,
        rigid.matrix3.y_axis,
        rigid.matrix3.z_axis,
    ];
    for (column, (a, b)) in columns
        .into_iter()
        .zip(local.min.into_iter().zip(local.max))
    {
        let a = column.as_dvec3() * f64::from(a);
        let b = column.as_dvec3() * f64::from(b);
        low += a.min(b);
        high += a.max(b);
        magnitude += a.abs().max(b.abs());
    }
    // Reserve outward error for the same sequence of f32 vertex products and
    // sums the stock and packed raster paths use.
    let roundoff = magnitude * (8. * f64::from(f32::EPSILON))
        + DVec3::splat(8. * f64::from(f32::MIN_POSITIVE));
    let low = (low - roundoff).as_vec3().to_array().map(f32::next_down);
    let high = (high + roundoff).as_vec3().to_array().map(f32::next_up);
    let [x, y, z] = columns;
    let t = rigid.translation;
    low.into_iter()
        .chain(high)
        .all(f32::is_finite)
        .then_some(CasterInstance {
            affine: std::array::from_fn(|row| [x[row], y[row], z[row], t[row]]),
            bounds: CasterBounds { low, high },
        })
}
