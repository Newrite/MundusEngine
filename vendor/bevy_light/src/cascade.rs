//! Provides shadow cascade configuration and construction helpers.

use bevy_camera::{Camera, Projection};
use bevy_ecs::{entity::EntityHashMap, prelude::*};
use bevy_math::{ops, Mat4, Vec3, Vec3A, Vec4};
use bevy_reflect::prelude::*;
use bevy_transform::components::GlobalTransform;

use crate::{DirectionalLight, DirectionalLightShadowMap};

/// Controls how cascaded shadow mapping works.
/// Prefer using [`CascadeShadowConfigBuilder`] to construct an instance.
///
/// ```
/// # use bevy_light::CascadeShadowConfig;
/// # use bevy_light::CascadeShadowConfigBuilder;
/// # use bevy_utils::default;
/// #
/// let config: CascadeShadowConfig = CascadeShadowConfigBuilder {
///   maximum_distance: 100.0,
///   ..default()
/// }.into();
/// ```
#[derive(Component, Clone, Debug, Reflect)]
#[reflect(Component, Default, Debug, Clone)]
pub struct CascadeShadowConfig {
    /// The (positive) distance to the far boundary of each cascade.
    pub bounds: Vec<f32>,
    /// The proportion of overlap each cascade has with the previous cascade.
    pub overlap_proportion: f32,
    /// The (positive) distance to the near boundary of the first cascade.
    pub minimum_distance: f32,
}

impl Default for CascadeShadowConfig {
    fn default() -> Self {
        CascadeShadowConfigBuilder::default().into()
    }
}

fn calculate_cascade_bounds(
    num_cascades: usize,
    nearest_bound: f32,
    shadow_maximum_distance: f32,
) -> Vec<f32> {
    if num_cascades == 1 {
        return vec![shadow_maximum_distance];
    }
    let base = ops::powf(
        shadow_maximum_distance / nearest_bound,
        1.0 / (num_cascades - 1) as f32,
    );
    (0..num_cascades)
        .map(|i| nearest_bound * ops::powf(base, i as f32))
        .collect()
}

/// Builder for [`CascadeShadowConfig`].
#[derive(Clone)]
pub struct CascadeShadowConfigBuilder {
    /// The number of shadow cascades.
    /// More cascades increases shadow quality by mitigating perspective aliasing - a phenomenon where areas
    /// nearer the camera are covered by fewer shadow map texels than areas further from the camera, causing
    /// blocky looking shadows.
    ///
    /// This does come at the cost increased rendering overhead, however this overhead is still less
    /// than if you were to use fewer cascades and much larger shadow map textures to achieve the
    /// same quality level.
    ///
    /// In case rendered geometry covers a relatively narrow and static depth relative to camera, it may
    /// make more sense to use fewer cascades and a higher resolution shadow map texture as perspective aliasing
    /// is not as much an issue. Be sure to adjust `minimum_distance` and `maximum_distance` appropriately.
    pub num_cascades: usize,
    /// The minimum shadow distance, which can help improve the texel resolution of the first cascade.
    /// Areas nearer to the camera than this will likely receive no shadows.
    ///
    /// NOTE: Due to implementation details, this usually does not impact shadow quality as much as
    /// `first_cascade_far_bound` and `maximum_distance`. At many view frustum field-of-views, the
    /// texel resolution of the first cascade is dominated by the width / height of the view frustum plane
    /// at `first_cascade_far_bound` rather than the depth of the frustum from `minimum_distance` to
    /// `first_cascade_far_bound`.
    pub minimum_distance: f32,
    /// The maximum shadow distance.
    /// Areas further from the camera than this will likely receive no shadows.
    pub maximum_distance: f32,
    /// Sets the far bound of the first cascade, relative to the view origin.
    /// In-between cascades will be exponentially spaced relative to the maximum shadow distance.
    /// NOTE: This is ignored if there is only one cascade, the maximum distance takes precedence.
    pub first_cascade_far_bound: f32,
    /// Sets the overlap proportion between cascades.
    /// The overlap is used to make the transition from one cascade's shadow map to the next
    /// less abrupt by blending between both shadow maps.
    pub overlap_proportion: f32,
}

impl CascadeShadowConfigBuilder {
    /// Returns the cascade config as specified by this builder.
    pub fn build(&self) -> CascadeShadowConfig {
        assert!(
            self.num_cascades > 0,
            "num_cascades must be positive, but was {}",
            self.num_cascades
        );
        assert!(
            self.minimum_distance >= 0.0,
            "maximum_distance must be non-negative, but was {}",
            self.minimum_distance
        );
        assert!(
            self.num_cascades == 1 || self.minimum_distance < self.first_cascade_far_bound,
            "minimum_distance must be less than first_cascade_far_bound, but was {}",
            self.minimum_distance
        );
        assert!(
            self.maximum_distance > self.minimum_distance,
            "maximum_distance must be greater than minimum_distance, but was {}",
            self.maximum_distance
        );
        assert!(
            (0.0..1.0).contains(&self.overlap_proportion),
            "overlap_proportion must be in [0.0, 1.0) but was {}",
            self.overlap_proportion
        );
        CascadeShadowConfig {
            bounds: calculate_cascade_bounds(
                self.num_cascades,
                self.first_cascade_far_bound,
                self.maximum_distance,
            ),
            overlap_proportion: self.overlap_proportion,
            minimum_distance: self.minimum_distance,
        }
    }
}

impl Default for CascadeShadowConfigBuilder {
    fn default() -> Self {
        // The defaults are chosen to be similar to be Unity, Unreal, and Godot.
        // Unity: first cascade far bound = 10.05, maximum distance = 150.0
        // Unreal Engine 5: maximum distance = 200.0
        // Godot: first cascade far bound = 10.0, maximum distance = 100.0
        Self {
            // Currently only support one cascade in WebGL 2.
            num_cascades: if cfg!(all(
                feature = "webgl",
                target_arch = "wasm32",
                not(feature = "webgpu")
            )) {
                1
            } else {
                4
            },
            minimum_distance: 0.1,
            maximum_distance: 150.0,
            first_cascade_far_bound: 10.0,
            overlap_proportion: 0.2,
        }
    }
}

impl From<CascadeShadowConfigBuilder> for CascadeShadowConfig {
    fn from(builder: CascadeShadowConfigBuilder) -> Self {
        builder.build()
    }
}

/// A [`DirectionalLight`]'s per-view list of [`Cascade`]s.
#[derive(Component, Clone, Debug, Default, Reflect)]
#[reflect(Component, Debug, Default, Clone)]
pub struct Cascades {
    /// Map from a view to the configuration of each of its [`Cascade`]s.
    pub cascades: EntityHashMap<Vec<Cascade>>,
}

impl Cascades {
    /// Both cameras sample this fitted projection when their physical layers can be shared.
    pub fn is_shared(&self, view: Entity, cascade: usize) -> bool {
        self.cascades.get(&view).and_then(|maps| maps.get(cascade)).is_some_and(|map| map.shared_with.is_some())
    }
}

/// A single cascade of a view's shadow map cascade. Several of these are
/// used to cover most of the view to ensure most geometry gets shadows, with
/// some overlap for blending at cascade transitions. Farther away cascades
/// are larger and have a lower effective shadowmap texel per world unit
/// resolution. All cascades have the same pixel dimensions however.
#[derive(Clone, Debug, Default, Reflect)]
#[reflect(Clone, Default)]
pub struct Cascade {
    /// Main-world camera of the other receiver of a fitted, current-light projection.
    pub shared_with: Option<Entity>,
    /// This eye's world-space receiver split, in the near/far corner order of
    /// `CameraProjection::get_frustum_corners`. Shared projections retain each eye's own split.
    pub receiver_corners: Option<[Vec3; 8]>,
    /// Margin added to the producer projection, in texels of the unguarded map.
    pub receiver_guard_texels: f32,
    /// Additional projected receiver cut applied to this producer's caster roster.
    /// None leaves the full stock projection as the coverage authority.
    #[reflect(ignore)]
    pub caster_receiver_region: Option<std::sync::Arc<crate::shadow_spatial::ProjectedShadowReceivers>>,
    /// The transform of the light, i.e. the view to world matrix.
    pub world_from_cascade: Mat4,
    /// The orthographic projection for this cascade.
    pub clip_from_cascade: Mat4,
    /// The view-projection matrix for this cascade, converting world space into light clip space.
    /// Importantly, this is derived and stored separately from `view_transform` and `projection` to
    /// ensure shadow stability.
    pub clip_from_world: Mat4,
    /// Size of each shadow map texel in world units.
    pub texel_size: f32,
}

impl Cascade {
    /// Add a margin to the fitted projection, including both depth planes,
    /// and snap its center to the enlarged projection's texel grid.
    pub fn with_receiver_guard(&self, atlas_edge: u32, guard_texels: f32) -> Option<Self> {
        let size = atlas_edge as f32;
        let stock_texel = self.texel_size;
        let depth = self.clip_from_cascade.z_axis.z.recip();
        if atlas_edge == 0
            || !guard_texels.is_finite()
            || guard_texels < 0.
            || !stock_texel.is_finite()
            || stock_texel <= 0.
            || !depth.is_finite()
            || depth <= 0.
            || !self.clip_from_world.is_finite()
            || !self.clip_from_cascade.is_finite()
        {
            return None;
        }
        if guard_texels == 0. {
            return Some(self.clone());
        }

        let guard = guard_texels * stock_texel;
        let texel_size = stock_texel * (1. + 2. * guard_texels / size);
        let width = size * texel_size;
        let depth_scale = depth / (depth + 2. * guard);
        let world_from_light = Mat4::from_cols(
            self.world_from_cascade.x_axis,
            self.world_from_cascade.y_axis,
            self.world_from_cascade.z_axis,
            Vec4::W,
        );
        let center = world_from_light
            .transpose()
            .transform_point3(self.world_from_cascade.w_axis.truncate())
            .truncate();
        let snapped = (center / texel_size).floor() * texel_size;
        let offset = (center - snapped) * (2. / width);
        let remap = Mat4::from_cols(
            Vec4::X * (stock_texel / texel_size),
            Vec4::Y * (stock_texel / texel_size),
            Vec4::Z * depth_scale,
            Vec4::new(offset.x, offset.y, (1. - depth_scale) * 0.5, 1.),
        );
        let clip_from_world = remap * self.clip_from_world;
        let clip_from_cascade = remap * self.clip_from_cascade;
        (width.is_finite()
            && depth_scale > 0.
            && clip_from_world.is_finite()
            && clip_from_cascade.is_finite())
        .then(|| Self {
            clip_from_world,
            clip_from_cascade,
            texel_size,
            receiver_guard_texels: guard_texels,
            caster_receiver_region: None,
            ..self.clone()
        })
    }
}

/// Sets up [`Cascades`] for all shadow mapped [`DirectionalLight`]s.
pub fn build_directional_light_cascades(
    directional_light_shadow_map: Res<DirectionalLightShadowMap>,
    views: Query<(Entity, &GlobalTransform, &Projection, &Camera)>,
    mut lights: Query<(
        &GlobalTransform,
        &DirectionalLight,
        &CascadeShadowConfig,
        &mut Cascades,
    )>,
) {
    let views = views
        .iter()
        .filter_map(|(entity, transform, projection, camera)| {
            if camera.is_active {
                Some((entity, projection, transform.to_matrix()))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    for (transform, directional_light, cascades_config, mut cascades) in &mut lights {
        if !directional_light.shadow_maps_enabled {
            continue;
        }
        cascades.cascades.clear();

        // It is very important to the numerical and thus visual stability of shadows that
        // `world_from_light` has orthogonal upper-left 3x3 and zero translation.
        // Even though only the direction (i.e. rotation) of the light matters, we don't constrain
        // users to not change any other aspects of the transform - there's no guarantee
        // `transform.to_matrix()` will give us a matrix with our desired properties.
        // Instead, we directly create a good matrix from just the rotation.
        let world_from_light = Mat4::from_quat(transform.rotation());
        // The transpose is the inverse for orthogonal matrices.
        let light_from_world = world_from_light.transpose();

        for (view_entity, projection, world_from_view) in views.iter().copied() {
            let light_view_from_camera = light_from_world * world_from_view;
            let overlap_factor = 1.0 - cascades_config.overlap_proportion;
            let far_bounds = cascades_config.bounds.iter();
            let near_bounds = [cascades_config.minimum_distance]
                .into_iter()
                .chain(far_bounds.clone().map(|bound| overlap_factor * bound));
            let view_cascades = near_bounds
                .zip(far_bounds)
                .map(|(near_bound, far_bound)| {
                    // Negate bounds as -z is camera forward direction.
                    let corners = projection.get_frustum_corners(-near_bound, -far_bound);
                    calculate_cascade(
                        corners,
                        directional_light_shadow_map.size as f32,
                        world_from_light,
                        light_view_from_camera,
                        world_from_view,
                    )
                })
                .collect();
            cascades.cascades.insert(view_entity, view_cascades);
        }
    }
}

/// Returns a [`Cascade`] for the frustum defined by `frustum_corners`.
///
/// The corner vertices should be specified in the following order:
/// first the bottom right, top right, top left, bottom left for the near plane, then similar for the far plane.
///
/// See this [reference](https://developer.download.nvidia.com/SDK/10.5/opengl/src/cascaded_shadow_maps/doc/cascaded_shadow_maps.pdf) for more details.
fn calculate_cascade(
    frustum_corners: [Vec3A; 8],
    cascade_texture_size: f32,
    world_from_light: Mat4,
    light_from_camera: Mat4,
    world_from_view: Mat4,
) -> Cascade {
    let mut min = Vec3A::splat(f32::MAX);
    let mut max = Vec3A::splat(f32::MIN);
    let mut finite_receivers = true;
    let receiver_corners = frustum_corners.map(|corner_camera_view| {
        let corner_light_view = light_from_camera.transform_point3a(corner_camera_view);
        min = min.min(corner_light_view);
        max = max.max(corner_light_view);
        let world_corner = world_from_view.transform_point3a(corner_camera_view);
        finite_receivers &= world_corner.is_finite();
        Vec3::from(world_corner)
    });

    // NOTE: Use the larger of the frustum slice far plane diagonal and body diagonal lengths as this
    //       will be the maximum possible projection size. Use the ceiling to get an integer which is
    //       very important for floating point stability later. It is also important that these are
    //       calculated using the original camera space corner positions for floating point precision
    //       as even though the lengths using corner_light_view above should be the same, precision can
    //       introduce small but significant differences.
    // NOTE: The size remains the same unless the view frustum or cascade configuration is modified.
    let body_diagonal = (frustum_corners[0] - frustum_corners[6]).length_squared();
    let far_plane_diagonal = (frustum_corners[4] - frustum_corners[6]).length_squared();
    let cascade_diameter = body_diagonal.max(far_plane_diagonal).sqrt().ceil();

    Cascade {
        receiver_corners: finite_receivers.then_some(receiver_corners),
        ..cascade_from_bounds(
            min,
            max,
            cascade_diameter,
            cascade_texture_size,
            world_from_light,
        )
    }
}

/// Fit both complete receiver slices on the finer native texel grid. The normal stock
/// map size and light axes are retained; either view can decline sharing independently.
pub fn fit_directional_cascade_pair(
    eyes: [(Entity, [Vec3A; 8], Mat4, &mut Cascade); 2],
    world_from_light: Mat4,
    size: f32,
    bias_and_filter_guard: f32,
) -> bool {
    let [(first, corners_a, world_a, a), (second, corners_b, world_b, b)] = eyes;
    let diameter = a.texel_size.min(b.texel_size) * size;
    if first == second || !diameter.is_finite() || diameter <= 0. || !bias_and_filter_guard.is_finite() {
        return false;
    }
    let mut min = Vec3A::splat(f32::INFINITY);
    let mut max = Vec3A::splat(f32::NEG_INFINITY);
    for (corners, world) in [(corners_a, world_a), (corners_b, world_b)] {
        let light_from_view = world_from_light.transpose() * world;
        for corner in corners {
            let p = light_from_view.transform_point3a(corner);
            if !p.is_finite() {
                return false;
            }
            min = min.min(p);
            max = max.max(p);
        }
    }
    // A snapped center can move by one texel. Leave room on both edges for it
    // and for receiver bias and filtering.
    let guard = bias_and_filter_guard + diameter / size;
    if (max.x - min.x).max(max.y - min.y) + 2. * guard > diameter || max.z <= min.z {
        return false;
    }
    let common = cascade_from_bounds(min, max, diameter, size, world_from_light);
    if !common.clip_from_world.is_finite() {
        return false;
    }
    *a = Cascade {
        shared_with: Some(second),
        receiver_corners: a.receiver_corners,
        ..common.clone()
    };
    *b = Cascade {
        shared_with: Some(first),
        receiver_corners: b.receiver_corners,
        ..common
    };
    true
}

fn cascade_from_bounds(
    min: Vec3A,
    max: Vec3A,
    cascade_diameter: f32,
    cascade_texture_size: f32,
    world_from_light: Mat4,
) -> Cascade {
    // NOTE: If we ensure that cascade_texture_size is a power of 2, then as we made cascade_diameter an
    //       integer, cascade_texel_size is then an integer multiple of a power of 2 and can be
    //       exactly represented in a floating point value.
    let cascade_texel_size = cascade_diameter / cascade_texture_size;
    // NOTE: For shadow stability it is very important that the near_plane_center is at integer
    //       multiples of the texel size to be exactly representable in a floating point value.
    let near_plane_center = Vec3A::new(
        (0.5 * (min.x + max.x) / cascade_texel_size).floor() * cascade_texel_size,
        (0.5 * (min.y + max.y) / cascade_texel_size).floor() * cascade_texel_size,
        // NOTE: max.z is the near plane for right-handed y-up
        max.z,
    );

    // It is critical for `cascade_from_world` to be stable. So rather than forming `world_from_cascade`
    // and inverting it, which risks instability due to numerical precision, we directly form
    // `cascade_from_world` as the reference material suggests.
    let world_from_light_transpose = world_from_light.transpose();
    let cascade_from_world = Mat4::from_cols(
        world_from_light_transpose.x_axis,
        world_from_light_transpose.y_axis,
        world_from_light_transpose.z_axis,
        (-near_plane_center).extend(1.0),
    );
    let world_from_cascade = Mat4::from_cols(
        world_from_light.x_axis,
        world_from_light.y_axis,
        world_from_light.z_axis,
        world_from_light * near_plane_center.extend(1.0),
    );

    // Right-handed orthographic projection, centered at `near_plane_center`.
    // NOTE: This is different from the reference material, as we use reverse Z.
    let r = (max.z - min.z).recip();
    let clip_from_cascade = Mat4::from_cols(
        Vec4::new(2.0 / cascade_diameter, 0.0, 0.0, 0.0),
        Vec4::new(0.0, 2.0 / cascade_diameter, 0.0, 0.0),
        Vec4::new(0.0, 0.0, r, 0.0),
        Vec4::new(0.0, 0.0, 1.0, 1.0),
    );

    let clip_from_world = clip_from_cascade * cascade_from_world;
    Cascade {
        shared_with: None,
        receiver_corners: None,
        receiver_guard_texels: 0.,
        caster_receiver_region: None,
        world_from_cascade,
        clip_from_cascade,
        clip_from_world,
        texel_size: cascade_texel_size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_projection_keeps_each_eyes_current_world_split() {
        let corners = Projection::default().get_frustum_corners(-10., -20.);
        let poses =
            [Vec3::new(300., 12., 80.), Vec3::new(300., 10., 80.)].map(Mat4::from_translation);
        let light = Mat4::from_rotation_y(0.3);
        let size = 2048.;
        let [mut main, mut mirror] = poses
            .map(|world| calculate_cascade(corners, size, light, light.transpose() * world, world));
        let expected =
            poses.map(|world| corners.map(|corner| world.transform_point3(Vec3::from(corner))));
        assert_ne!(expected[0], expected[1]);
        assert_eq!(main.receiver_corners, Some(expected[0]));
        assert_eq!(mirror.receiver_corners, Some(expected[1]));
        let [a, b] = [1, 2].map(Entity::from_bits);
        assert!(fit_directional_cascade_pair(
            [
                (a, corners, poses[0], &mut main),
                (b, corners, poses[1], &mut mirror)
            ],
            light,
            size,
            0.,
        ));
        assert_eq!(main.clip_from_world, mirror.clip_from_world);
        assert_eq!(main.clone().receiver_corners, Some(expected[0]));
        assert_eq!(mirror.clone().receiver_corners, Some(expected[1]));

        let [guarded_main, guarded_mirror] =
            [&main, &mirror].map(|cascade| cascade.with_receiver_guard(size as u32, 32.).unwrap());
        assert_eq!(guarded_main.clip_from_world, guarded_mirror.clip_from_world);
        assert!(guarded_main.texel_size > main.texel_size);
        for (guarded, corners) in [guarded_main, guarded_mirror].into_iter().zip(expected) {
            assert_eq!(guarded.receiver_corners, Some(corners));
            for corner in corners {
                let clip = guarded.clip_from_world.transform_point3(corner);
                assert!(clip.x.abs() < 1. && clip.y.abs() < 1. && (0.0..1.).contains(&clip.z));
            }
        }
        assert!(main.with_receiver_guard(0, 32.).is_none());
        assert!(main.with_receiver_guard(size as u32, f32::NAN).is_none());

        assert!(!fit_directional_cascade_pair(
            [
                (a, corners, poses[0], &mut main),
                (b, corners, poses[1], &mut mirror)
            ],
            light,
            size,
            100.,
        ));
        assert_eq!(main.receiver_corners, Some(expected[0]));
        assert_eq!(mirror.receiver_corners, Some(expected[1]));
        assert_eq!(Cascade::default().receiver_corners, None);
    }
}
