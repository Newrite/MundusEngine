use bevy::{
    asset::RenderAssetUsages,
    camera::{RenderTarget, ScalingMode},
    image::ImageSampler,
    light::CascadeShadowConfigBuilder,
    prelude::*,
    render::{RenderApp, extract_resource::ExtractResource, view::NoIndirectDrawing},
};

/// Each caster is one ordinary prepared direct draw. The masked rectangle
/// covers the interior of an opaque backplate, with alternating opaque and clear texels.
pub(super) const MASK_Z: f32 = -9.;
pub(super) const MASK_HALF: f32 = 2.;

#[derive(Clone, Resource, ExtractResource)]
#[extract_app(RenderApp)]
pub(super) struct Sources {
    pub camera: Entity,
    pub light: Entity,
    pub casters: [Entity; 2],
    pub meshes: [AssetId<Mesh>; 2],
    pub materials: [AssetId<StandardMaterial>; 2],
    pub alpha: AssetId<Image>,
}

pub(super) fn setup(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    let size = wgpu::Extent3d {
        width: 8,
        height: 8,
        depth_or_array_layers: 1,
    };
    let pixels = (0..64)
        .flat_map(|index| {
            let alpha = if (index / 8 + index % 8) % 2 == 0 {
                255
            } else {
                0
            };
            [255, 255, 255, alpha]
        })
        .collect();
    let mut alpha = Image::new(
        size,
        wgpu::TextureDimension::D2,
        pixels,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD,
    );
    alpha.sampler = ImageSampler::nearest();
    let alpha = images.add(alpha);
    let mesh = [
        meshes.add(Rectangle::new(7., 7.)),
        meshes.add(Rectangle::new(2. * MASK_HALF, 2. * MASK_HALF)),
    ];
    let material = [
        materials.add(StandardMaterial {
            cull_mode: None,
            ..default()
        }),
        materials.add(StandardMaterial {
            cull_mode: None,
            alpha_mode: AlphaMode::Mask(0.5),
            base_color_texture: Some(alpha.clone()),
            ..default()
        }),
    ];
    let casters = std::array::from_fn(|index| {
        commands
            .spawn((
                Mesh3d(mesh[index].clone()),
                MeshMaterial3d(material[index].clone()),
                Transform::from_xyz(0., 0., if index == 0 { -12. } else { MASK_Z }),
            ))
            .id()
    });
    let target = images.add(Image::new_target_texture(
        256,
        256,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        None,
    ));
    let camera = commands
        .spawn((
            Camera3d::default(),
            RenderTarget::Image(target.into()),
            Projection::Orthographic(OrthographicProjection {
                scaling_mode: ScalingMode::FixedVertical {
                    viewport_height: 12.,
                },
                far: 40.,
                ..OrthographicProjection::default_3d()
            }),
            Transform::from_xyz(0., 0., 12.),
            Msaa::Off,
            NoIndirectDrawing,
        ))
        .id();
    let light = commands
        .spawn((
            DirectionalLight {
                shadow_maps_enabled: true,
                ..default()
            },
            CascadeShadowConfigBuilder {
                num_cascades: 4,
                first_cascade_far_bound: 1.,
                maximum_distance: 30.,
                ..default()
            }
            .build(),
            Transform::IDENTITY,
        ))
        .id();
    commands.insert_resource(Sources {
        camera,
        light,
        casters,
        meshes: mesh.map(|asset| asset.id()),
        materials: material.map(|asset| asset.id()),
        alpha: alpha.id(),
    });
}
