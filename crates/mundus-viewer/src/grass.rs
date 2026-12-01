use std::ops::AddAssign;

use bevy::{
    asset::RenderAssetUsages,
    camera::visibility::RenderLayers,
    ecs::system::SystemParam,
    prelude::*,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
};
use bevy_grass::{
    GrassStats, GrassSystems,
    prelude::{
        FarGrassPlugin, GrassField, GrassFieldOverrides, GrassGround, GrassPlugin, GrassSettings,
        GrassStyle,
    },
    set_grass_budget,
};
use mundus_world::{GrassPatch, GrassPatchIndex, TerrainLayout, TerrainPage};

use crate::{
    config::TerrainGrass,
    memory::{BackingKind, Consumer, Memory, dedicated_render_budget},
};

const SUBDIVISIONS: u32 = 4;
const FAR_FOOTPRINT_HALF_METERS: f32 = 16.0;

pub(crate) fn install(
    app: &mut App,
    profile: TerrainGrass,
    terrain_detail_radius: f32,
    evidence: bool,
) {
    app.add_plugins((
        GrassPlugin {
            settings: GrassSettings {
                radius: profile
                    .radius_meters
                    .unwrap_or(terrain_detail_radius.max(1.0)),
                density_scale: profile.density_scale,
                instance_capacity: profile.instance_gpu_bytes.get()
                    / GrassSettings::INSTANCE_CAPACITY_BYTES,
                readback_interval: if evidence {
                    12
                } else {
                    GrassSettings::HIGH.readback_interval
                },
                ..GrassSettings::HIGH
            },
            fixed_time: evidence.then_some(0.0),
            wind: !evidence,
            ..default()
        },
        FarGrassPlugin,
    ));
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Vegetation, BackingKind::Dedicated);
    set_grass_budget(app, dedicated_render_budget(account));
    if evidence {
        app.add_systems(PostUpdate, record_gpu_stats.after(GrassSystems::Rebuild));
    }
}

fn record_gpu_stats(stats: Res<GrassStats>, mut last_reading: Local<u64>) {
    let gpu = &stats.gpu;
    if gpu.readings == *last_reading {
        return;
    }
    *last_reading = gpu.readings;
    info!(
        "grass GPU readings={} generated_blades={} chunk_slices={} overflows={} resident_fields={} dropped_fields={} layout_rebuilds={} last_rebuild_us={}",
        gpu.readings,
        gpu.total_blades(),
        gpu.slices,
        gpu.overflows,
        stats.tables.fields,
        stats.tables.fields_dropped,
        stats.tables.layout_rebuilds,
        stats.tables.last_rebuild.as_micros(),
    );
}

#[derive(SystemParam)]
pub(crate) struct GrassAssets<'w> {
    styles: ResMut<'w, Assets<GrassStyle>>,
    images: ResMut<'w, Assets<Image>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PageStats {
    pub fields: usize,
    pub map_bytes: u64,
    pub covered_texels: usize,
}

impl AddAssign for PageStats {
    fn add_assign(&mut self, other: Self) {
        self.fields += other.fields;
        self.map_bytes += other.map_bytes;
        self.covered_texels += other.covered_texels;
    }
}

pub(crate) struct Page {
    fields: Vec<Field>,
    stats: PageStats,
}

struct Field {
    size: Vec2,
    translation: Vec3,
    style: GrassStyle,
    overrides: GrassFieldOverrides,
    height: Option<Image>,
    mask: Option<Image>,
}

impl Page {
    pub(crate) fn stats(&self) -> PageStats {
        self.stats
    }

    pub(crate) fn spawn(
        self,
        commands: &mut Commands,
        assets: &mut GrassAssets<'_>,
        parent: Entity,
        layers: RenderLayers,
    ) -> Entity {
        let root = commands
            .spawn((Transform::IDENTITY, Visibility::Inherited, ChildOf(parent)))
            .id();
        for field in self.fields {
            let mut grass = GrassField::new(field.size, field.style, &mut assets.styles);
            if let Some(height) = field.height {
                grass.ground = GrassGround::Heightmap {
                    image: assets.images.add(height),
                    height_scale: 1.0,
                };
            }
            grass.density_map = field.mask.map(|image| assets.images.add(image));
            commands.spawn((
                grass,
                field.overrides,
                Transform::from_translation(field.translation),
                Visibility::Inherited,
                layers.clone(),
                ChildOf(root),
            ));
        }
        root
    }
}

fn accepts_material(patch: &GrassPatch, material: u16) -> bool {
    patch.terrain_materials.is_empty() || patch.terrain_materials.binary_search(&material).is_ok()
}

fn style(patch: &GrassPatch) -> GrassStyle {
    let mut style = GrassStyle::MEADOW;
    let [r, g, b] = patch.color;
    let color = Color::srgb(r, g, b);
    style.density = patch.density;
    style.blade.height = Vec2::from(patch.blade_height);
    style.blade.width = patch.blade_width;
    style.blade.root_color = color;
    style.blade.tip_color = color;
    style.variation.patch_amount = 0.0;
    style.variation.dry_tips = 0.0;
    style.variation.dead_share = 0.0;
    style.variation.tufts = 0.0;
    style.variation.bare_share = 0.0;
    style.ground_tint.amount = 0.0;
    style.species = std::borrow::Cow::Borrowed(&[]);
    style
}

fn translation(min: [f32; 2], max: [f32; 2], height: f32) -> Vec3 {
    Vec3::new(min[0].midpoint(max[0]), height, min[1].midpoint(max[1]))
}

fn heightmap_size(size: Vec2, spacing: f32) -> UVec2 {
    (size / spacing * SUBDIVISIONS as f32)
        .ceil()
        .as_uvec2()
        .clamp(
            UVec2::ONE,
            UVec2::splat(TerrainLayout::PAGE_CELLS * SUBDIVISIONS),
        )
}

fn map_bytes(texels: UVec2, masked: bool) -> u64 {
    let pixels = u64::from(texels.x) * u64::from(texels.y);
    // The upstream scene buffer stores one height per word and two mask texels per word.
    4 * (pixels + if masked { pixels.div_ceil(2) } else { 0 })
}

pub(crate) fn page_reservation(
    patches: &GrassPatchIndex,
    layout: &TerrainLayout,
    coord: [u32; 2],
) -> u64 {
    let Some(bounds) = layout.page_bounds(coord) else {
        return 0;
    };
    let mut bytes = 0u64;
    patches.for_each_clip(bounds, |clip| {
        let size = Vec2::from(clip.max) - Vec2::from(clip.min);
        bytes = bytes.saturating_add(map_bytes(
            heightmap_size(size, layout.spacing),
            !clip.patch.terrain_materials.is_empty(),
        ));
    });
    bytes
}

fn image(texels: UVec2, data: Vec<u8>, format: TextureFormat) -> Image {
    Image::new(
        Extent3d {
            width: texels.x,
            height: texels.y,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        data,
        format,
        RenderAssetUsages::MAIN_WORLD,
    )
}

pub(crate) fn build_page(
    patches: &GrassPatchIndex,
    layout: &TerrainLayout,
    coord: [u32; 2],
    page: &TerrainPage,
) -> Option<Page> {
    let bounds = layout.page_bounds(coord)?;
    let mut fields = Vec::new();
    let mut bytes = 0;
    let mut covered_texels = 0;
    // The page worker has the canonical, revision-checked terrain samples before GPU upload.
    patches.clipped(bounds).for_each(|clip| {
        let size = Vec2::from(clip.max) - Vec2::from(clip.min);
        let texels = heightmap_size(size, layout.spacing);
        let masked = !clip.patch.terrain_materials.is_empty();
        let pixels = (texels.x * texels.y) as usize;
        let mut heights = Vec::with_capacity(pixels * 4);
        let mut mask = masked.then(|| Vec::with_capacity(pixels * 2));
        let mut covered = if masked { 0 } else { pixels };
        for z in 0..texels.y {
            for x in 0..texels.x {
                let at = std::array::from_fn(|axis| {
                    let start = f64::from(clip.min[axis]);
                    let span = f64::from(clip.max[axis]) - start;
                    let fraction = (f64::from([x, z][axis]) + 0.5) / f64::from(texels[axis]);
                    (start + span * fraction) as f32
                });
                let Some(surface) = layout.fine_surface_at(coord, page, at) else {
                    return;
                };
                heights.extend(surface.height.to_le_bytes());
                if let Some(mask) = &mut mask {
                    let allowed = accepts_material(clip.patch, surface.material);
                    covered += usize::from(allowed);
                    mask.extend([if allowed { 255 } else { 0 }, 255]);
                }
            }
        }
        if covered != 0 {
            covered_texels += covered;
            bytes += map_bytes(texels, masked);
            let mut field = flat_field(clip.patch, clip.min, clip.max, 0.0);
            field.height = Some(image(texels, heights, TextureFormat::R32Float));
            field.mask = mask.map(|mask| image(texels, mask, TextureFormat::Rg8Unorm));
            fields.push(field);
        }
    });
    (!fields.is_empty()).then_some(Page {
        stats: PageStats {
            fields: fields.len(),
            map_bytes: bytes,
            covered_texels,
        },
        fields,
    })
}

fn flat_field(patch: &GrassPatch, min: [f32; 2], max: [f32; 2], height: f32) -> Field {
    Field {
        size: Vec2::from(max) - Vec2::from(min),
        translation: translation(min, max, height),
        style: style(patch),
        overrides: GrassFieldOverrides {
            seed: Some(patch.seed),
            ..default()
        },
        height: None,
        mask: None,
    }
}

// A room with no authored terrain can only supply its local ground plane.
pub(crate) fn flat_room(patches: &[GrassPatch], ground_y: f32) -> Option<Page> {
    let fields: Vec<_> = patches
        .iter()
        .filter(|patch| patch.terrain_materials.is_empty())
        .map(|patch| flat_field(patch, patch.min, patch.max, ground_y))
        .collect();
    (!fields.is_empty()).then(|| Page {
        stats: PageStats {
            fields: fields.len(),
            ..default()
        },
        fields,
    })
}

/// Premultiplied linear colour and coverage, sampled identically at every terrain LOD.
pub(crate) fn far_cover(patches: &GrassPatchIndex, xz: [f32; 2], material: u16) -> [f32; 4] {
    let bounds = [
        xz.map(|at| at - FAR_FOOTPRINT_HALF_METERS),
        xz.map(|at| at + FAR_FOOTPRINT_HALF_METERS),
    ];
    let mut coverage = 0.0;
    let mut tint = [0.0; 3];
    patches.for_each_clip(bounds, |clip| {
        if accepts_material(clip.patch, material) {
            // The blade hides roughly half the area at twelve blades per square metre.
            let weight = clip.population / (12.0 + f64::from(clip.patch.density));
            coverage += weight;
            let [r, g, b] = clip.patch.color;
            let color = Color::srgb(r, g, b).to_linear();
            for (channel, value) in tint.iter_mut().zip([color.red, color.green, color.blue]) {
                // Match FarGrass::new's darker grass colour when seen from afar.
                *channel += weight * f64::from(value) * 0.5;
            }
        }
    });
    if coverage == 0.0 {
        return [0.0; 4];
    }
    let footprint = f64::from((2.0 * FAR_FOOTPRINT_HALF_METERS).powi(2));
    let amount = (coverage / footprint).min(1.0);
    let [r, g, b] = tint.map(|channel| (channel * amount / coverage) as f32);
    [r, g, b, amount as f32]
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        app::TaskPoolPlugin,
        asset::{AssetApp, AssetEvent, AssetPlugin},
        ecs::system::SystemState,
        render::storage::ShaderBuffer,
        shader::Shader,
    };
    use bevy_grass::{GrassWind, GrassWindFrame};
    use mundus_world::{Terrain, TerrainLod, TerrainSample};

    fn patch() -> GrassPatch {
        GrassPatch {
            id: "meadow".into(),
            min: [0.0; 2],
            max: [2.0, 1.0],
            density: 24.0,
            seed: 42,
            blade_height: [0.12, 0.28],
            blade_width: 0.055,
            color: [0.2, 0.55, 0.1],
            terrain_materials: vec![7],
        }
    }

    #[test]
    fn terrain_wind_does_not_republish_the_shader_buffer_asset() {
        let mut app = App::new();
        app.add_plugins((TaskPoolPlugin::default(), AssetPlugin::default()))
            .init_asset::<Shader>()
            .init_asset::<ShaderBuffer>()
            .init_resource::<GrassSettings>()
            .init_resource::<GrassWindFrame>()
            .add_plugins(bevy_wilderness::streamed::StreamedTerrainPlugin);
        app.update();
        let buffers = app.world().resource::<Assets<ShaderBuffer>>();
        assert_eq!(buffers.len(), 1);
        let buffer = buffers.ids().next().unwrap();
        let mut events = app
            .world()
            .resource::<Messages<AssetEvent<ShaderBuffer>>>()
            .get_cursor_current();

        app.world_mut()
            .insert_resource(GrassWindFrame::from(GrassWind::STORM));
        app.world_mut().resource_mut::<GrassSettings>().radius += 10.0;
        app.update();

        let buffers = app.world().resource::<Assets<ShaderBuffer>>();
        assert_eq!(buffers.len(), 1);
        assert!(buffers.get(buffer).is_some());
        assert_eq!(
            events
                .read(app.world().resource::<Messages<AssetEvent<ShaderBuffer>>>())
                .count(),
            0
        );
    }

    #[test]
    fn edited_fine_page_rebuilds_grass_ground_and_material_coverage() {
        let mut terrain = Terrain {
            origin: [0.0; 2],
            spacing: 1.0,
            dimensions: [3, 2],
            samples: vec![
                TerrainSample {
                    height: 2.0,
                    material: 7
                };
                6
            ],
        };
        let layout = TerrainLayout::from(&terrain);
        let patch = patch();
        let index = GrassPatchIndex::new(vec![patch.clone()]);
        let build = |terrain: &Terrain| {
            let page = layout
                .build_page(terrain, [0; 2], TerrainLod::Fine)
                .unwrap();
            build_page(&index, &layout, [0; 2], &page)
        };
        let before = build(&terrain).unwrap();
        assert_eq!(before.stats.fields, 1);
        assert_eq!(before.stats.covered_texels, 32);
        assert_eq!(
            before.stats.map_bytes,
            page_reservation(&index, &layout, [0; 2])
        );
        let grass = &before.fields[0];
        assert_eq!(grass.overrides.seed, Some(patch.seed));
        assert_eq!(grass.style.density, patch.density);
        assert_eq!(grass.style.blade.height.to_array(), patch.blade_height);
        assert_eq!(grass.style.blade.width, patch.blade_width);

        for sample in &mut terrain.samples {
            sample.height = 4.0;
        }
        terrain.samples[0].material = 9;
        let after = build(&terrain).unwrap();
        assert!(after.stats.covered_texels < before.stats.covered_texels);
        assert_eq!(after.stats.map_bytes, before.stats.map_bytes);
        let heightmap = after.fields[0].height.as_ref().unwrap();
        assert!(
            heightmap
                .data
                .as_ref()
                .unwrap()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|&bytes| f32::from_le_bytes(bytes) == 4.0)
        );
        for sample in &mut terrain.samples {
            sample.material = 9;
        }
        assert!(build(&terrain).is_none());

        let turf = far_cover(&index, [1.0, 0.5], 7);
        assert!(turf.iter().all(|component| *component > 0.0));
        assert_eq!(far_cover(&index, [1.0, 0.5], 9), [0.0; 4]);
        assert_eq!(far_cover(&index, [100.0; 2], 7), [0.0; 4]);
    }

    #[test]
    fn field_inherits_room_lifetime_and_uses_its_render_layer() {
        let mut authored = patch();
        authored.terrain_materials.clear();
        let page = flat_room(&[authored], 4.0).unwrap();
        let mut world = World::new();
        world.init_resource::<Assets<GrassStyle>>();
        world.init_resource::<Assets<Image>>();
        let owner = world.spawn_empty().id();
        let mut state = SystemState::<(Commands, GrassAssets)>::new(&mut world);
        let (mut commands, mut assets) = state.get_mut(&mut world).unwrap();
        let layers = RenderLayers::layer(2);
        let root = page.spawn(&mut commands, &mut assets, owner, layers.clone());
        state.apply(&mut world);
        let (field, transform, actual_layers, child) = world
            .query_filtered::<(Entity, &Transform, &RenderLayers, &ChildOf), With<GrassField>>()
            .single(&world)
            .unwrap();
        assert_eq!(transform.translation, Vec3::new(1.0, 4.0, 0.5));
        assert_eq!(*actual_layers, layers);
        assert_eq!(child.parent(), root);
        assert!(world.despawn(owner));
        assert!(world.get_entity(root).is_err());
        assert!(world.get_entity(field).is_err());
    }
}
