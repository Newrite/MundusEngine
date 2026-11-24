//! Opt-in geometry selection for ordinary reflected depth, G-buffer and color draws.
use super::*;
use bevy_app::App;
use bevy_camera::MainPassResolutionOverride;
use bevy_core_pipeline::prepass::{AlphaMask3dPrepass, Opaque3dPrepass};
use bevy_math::Vec4Swizzles;
use bevy_render::material_bind_groups::{
    MaterialBindGroupAllocators, prepare_material_bind_groups,
};
use bevy_render::{
    Render, RenderApp, RenderSystems,
    erased_render_asset::ErasedRenderAssets,
    occlusion_culling::OcclusionCulling,
    view::{ViewDepthStencilTexture, ViewTarget},
};

type Levels = (usize, usize);

/// Current standard-planar bindings are ready for direct color witnesses.
#[derive(SystemSet, Clone, Debug, PartialEq, Eq, Hash)]
pub struct PrepareStockPlanarLods;

/// Use authored geometry in the ordinary linked planar passes. Optional
/// receipts count actual recorded static indexed commands.
pub fn install_stock_planar_lods(app: &mut App, apply: bool, receipts: bool) {
    let render = app.sub_app_mut(RenderApp);
    render
        .init_resource::<PlanarMeshLods>()
        .insert_resource(StockPlanarLods {
            apply,
            receipts,
            ..default()
        })
        .add_systems(
            Render,
            prepare
                .after(PrepareStaticMeshInstances)
                .after(prepare_material_bind_groups)
                .after(crate::opaque_snapshot::prepare_planar)
                .in_set(PrepareStockPlanarLods)
                .in_set(RenderSystems::PrepareBindGroups),
        );
    if receipts {
        render.add_systems(Render, report.in_set(RenderSystems::Cleanup));
    }
}

#[derive(Default)]
struct Counts {
    draws: AtomicU64,
    instances: AtomicU64,
    source: AtomicU64,
    actual: AtomicU64,
}

impl Counts {
    fn record(&self, source: u32, actual: u32, instances: u32) {
        let n = u64::from(instances);
        self.draws.fetch_add(1, Ordering::Relaxed);
        self.instances.fetch_add(n, Ordering::Relaxed);
        self.source
            .fetch_add(u64::from(source) * n, Ordering::Relaxed);
        self.actual
            .fetch_add(u64::from(actual) * n, Ordering::Relaxed);
    }

    fn read(&self) -> [u64; 4] {
        [&self.draws, &self.instances, &self.source, &self.actual]
            .map(|value| value.load(Ordering::Relaxed))
    }
}

pub(super) struct Selection {
    pub source: AssetId<Mesh>,
    pub target: AssetId<Mesh>,
    source_count: u32,
    tier: Option<usize>,
}

/// Current render-frame authority for the linked stock mirror only.
#[doc(hidden)]
#[derive(Default, Resource)]
pub struct StockPlanarLods {
    apply: bool,
    receipts: bool,
    owner: Option<(Entity, PlanarWaterLink)>,
    selected: MainEntityHashMap<Selection>,
    counts: [Counts; 6],
    tiers: Vec<(Levels, [Counts; 6])>,
    prepare_cpu_us: u64,
    held_nominations: usize,
    handoff_source_visits: usize,
}

const PHASES: [&str; 6] = [
    "opaque_depth",
    "mask_depth",
    "opaque_deferred",
    "mask_deferred",
    "opaque_color",
    "mask_color",
];

impl StockPlanarLods {
    pub(super) fn phase<P: PhaseItem>(&self, entity: Entity) -> Option<Phase<'_>> {
        if self.owner?.0 != entity {
            return None;
        }
        let phase = static_color_phase::<P>()?;
        Some(Phase { stock: self, phase })
    }
}

pub(super) fn static_color_phase<P: PhaseItem>() -> Option<usize> {
    [
        TypeId::of::<Opaque3dPrepass>(),
        TypeId::of::<AlphaMask3dPrepass>(),
        TypeId::of::<Opaque3dDeferred>(),
        TypeId::of::<AlphaMask3dDeferred>(),
        TypeId::of::<Opaque3d>(),
        TypeId::of::<AlphaMask3d>(),
    ]
    .iter()
    .position(|id| *id == TypeId::of::<P>())
}

#[derive(Clone, Copy)]
pub(super) struct Phase<'a> {
    stock: &'a StockPlanarLods,
    phase: usize,
}

impl<'a> Phase<'a> {
    pub(super) fn choice(&self, entity: MainEntity) -> Option<&'a Selection> {
        if self.stock.apply {
            self.stock.selected.get(&entity)
        } else {
            None
        }
    }

    pub(super) fn record(
        self,
        choice: Option<&Selection>,
        mesh: AssetId<Mesh>,
        actual: u32,
        instances: u32,
    ) {
        if !self.stock.receipts {
            return;
        }
        let source = choice
            .filter(|choice| mesh == choice.target)
            .map_or(actual, |choice| choice.source_count);
        self.stock.counts[self.phase].record(source, actual, instances);
        if let Some(tier) = choice
            .filter(|choice| mesh == choice.target)
            .and_then(|choice| choice.tier)
        {
            self.stock.tiers[tier].1[self.phase].record(source, actual, instances);
        }
    }
}

fn prepare(
    mut stock: ResMut<StockPlanarLods>,
    mut choices: ResMut<PlanarMeshLods>,
    steady: Option<Res<StaticMeshPrimarySteady>>,
    eyes: Query<&PlanarWaterReceiver, With<PlanarBinding>>,
    mirrors: Query<
        (
            Entity,
            &PlanarWaterCapture,
            &ExtractedView,
            &ViewTarget,
            &ViewDepthStencilTexture,
            &Msaa,
        ),
        (
            With<NoIndirectDrawing>,
            With<DepthPrepass>,
            Without<OcclusionCulling>,
            Without<MainPassResolutionOverride>,
        ),
    >,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    models: Res<StaticMeshInstanceBuffers>,
    material_instances: Res<RenderMaterialInstances>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    bindings: Res<MaterialBindGroupAllocators>,
    lightmaps: Res<RenderLightmaps>,
    ranges: Res<RenderVisibilityRanges>,
) {
    let started = stock.receipts.then(std::time::Instant::now);
    stock.owner = None;
    stock.selected.clear();
    if stock.receipts {
        stock.counts = default();
        stock.tiers.clear();
    }
    // PlanarBinding is established in PrepareResources from the reciprocal eye,
    // capture, current export target, viewport, camera order and mirror transform.
    let (Ok(eye), Ok((entity, capture, view, target, depth, msaa))) =
        (eyes.single(), mirrors.single())
    else {
        return;
    };
    let extent = view.viewport.zw();
    if eye.0 != capture.0
        || !choices.matches(view, capture.0)
        || *msaa != Msaa::Off
        || target.sampled_main_texture().is_some()
        || target.main_texture().width() != extent.x
        || target.main_texture().height() != extent.y
        || depth.texture().width() != extent.x
        || depth.texture().height() != extent.y
        || depth.texture().format() != CORE_3D_DEPTH_FORMAT
    {
        return;
    }
    stock.owner = Some((entity, capture.0));
    stock.handoff_source_visits = choices.set_covers(
        steady.as_deref().into_iter().flat_map(|s| s.planar_source_packets(entity, capture.0)),
    );
    stock.held_nominations = choices.held_count();
    let mut geometry = HashMap::<_, _>::default();
    let mut material = HashMap::<_, _>::default();
    for (&entity, nomination) in &choices.choices {
        let source = nomination.source;
        if !nomination.current(entity, source, &models)
            || material_instances.mesh_material(entity) != Some(nomination.material.untyped())
            || lightmaps.render_lightmaps.contains_key(&entity)
            || ranges.entity_has_crossfading_visibility_ranges(entity)
        {
            continue;
        }
        let Some(slot) = *material.entry(nomination.material).or_insert_with(|| {
            let prepared = materials.get(nomination.material.untyped())?;
            material_instances.bind_group(entity, &materials, &bindings)?;
            (!prepared.properties.reads_view_transmission_texture
                && matches!(
                    prepared.properties.alpha_mode,
                    AlphaMode::Opaque | AlphaMode::Mask(_) | AlphaMode::AlphaToCoverage
                ))
            .then_some(prepared.binding.slot)
        }) else {
            continue;
        };
        if models.bound_material_slot(entity) != Some(slot) {
            continue;
        }
        let Some(source_count) = *geometry
            .entry((source, nomination.target))
            .or_insert_with(|| nomination.source_index_count(&meshes, &allocator))
        else {
            continue;
        };
        let tier = stock.receipts.then(|| {
            stock
                .tiers
                .iter()
                .position(|(levels, _)| levels == &nomination.levels)
                .unwrap_or_else(|| {
                    let index = stock.tiers.len();
                    stock.tiers.push((nomination.levels, default()));
                    index
                })
        });
        stock.selected.insert(
            entity,
            Selection {
                source,
                target: nomination.target,
                tier,
                source_count,
            },
        );
    }
    if let Some(started) = started {
        stock.prepare_cpu_us = started.elapsed().as_micros() as u64;
    }
}

fn report(stock: Res<StockPlanarLods>, frame: Res<FrameCount>) {
    let Some((_, link)) = stock.owner else {
        return;
    };
    // Counts are updated after draw_indexed in the actual stock pass. Ordinary
    // (non-static) batches remain in the existing complete physical phase census.
    let phases = core::array::from_fn::<_, 6, _>(|i| (PHASES[i], stock.counts[i].read()));
    let tiers: Vec<_> = stock
        .tiers
        .iter()
        .flat_map(|(levels, rows)| {
            rows.iter()
                .enumerate()
                .map(move |(i, row)| (*levels, PHASES[i], row.read()))
                .filter(|(_, _, row)| row[0] != 0)
        })
        .collect();
    tracing::info!(
        app_frame = frame.0,
        camera = link.mirror.to_bits(),
        eye = link.eye.to_bits(),
        generation = link.revision,
        apply = stock.apply,
        prepared = stock.selected.len(),
        held_nominations = stock.held_nominations,
        handoff_source_visits = stock.handoff_source_visits,
        prepare_cpu_us = stock.prepare_cpu_us,
        ?phases,
        ?tiers,
        "stock planar static indexed draws recorded"
    );
}
