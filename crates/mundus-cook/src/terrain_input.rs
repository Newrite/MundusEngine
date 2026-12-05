//! Fold package-owned cell presence, height, and paint into the accepted native terrain.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    ops::Range,
};

use mundus_records::{
    Operation, PackageId, RecordKey, SpaceKey, TerrainKey, TerrainLayerKey, ValueView,
    storage::RecordStore,
};
use mundus_vfs::{Mount, ResourceFingerprint, Vfs};
use mundus_world::{
    Space, Terrain, TerrainSample,
    records_native::{
        MATERIAL_SCHEMA, Material, TERRAIN_LAYER_SCHEMA, TERRAIN_SCHEMA,
        spatial::SpatialDefinitions,
    },
};
use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;
pub const SECTION_KEY: &str = "records/terrain.json";

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainSectionMount {
    pub mount: usize,
    pub key: String,
}

#[derive(Clone, Debug)]
pub struct TerrainSectionReceipt {
    pub mount: usize,
    pub key: String,
    pub fingerprint: ResourceFingerprint,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainGrid {
    pub origin: [f32; 2],
    pub spacing: f32,
    pub paint_steps_per_cell: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainSection {
    pub version: u32,
    pub terrains: Vec<TerrainSectionField>,
}

impl Default for TerrainSection {
    fn default() -> Self {
        Self {
            version: VERSION,
            terrains: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainSectionField {
    pub terrain: TerrainKey,
    pub grid: TerrainGrid,
    pub operations: Vec<TerrainOperation>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "channel", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerrainOperation {
    Cell {
        coordinate: [i64; 2],
        present: bool,
    },
    Height {
        coordinate: [i64; 2],
        #[serde(deserialize_with = "required_option")]
        height: Option<f32>,
    },
    Paint {
        coordinate: [i64; 2],
        #[serde(deserialize_with = "required_option")]
        weights: Option<Vec<TerrainWeight>>,
    },
}

fn required_option<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(decoder)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerrainWeight {
    pub layer: TerrainLayerKey,
    pub weight: u16,
}

#[derive(Clone, Debug, Default)]
pub struct EffectiveTerrain {
    pub fields: BTreeMap<TerrainKey, TerrainField>,
    pub layers: BTreeMap<TerrainLayerKey, TerrainLayerDefinition>,
    /// Includes typed fields whose effective cell coverage is empty.
    pub claimed_spaces: BTreeSet<SpaceKey>,
}

impl EffectiveTerrain {
    pub fn material_roots(
        &self,
        mut includes_space: impl FnMut(&SpaceKey) -> bool,
    ) -> BTreeSet<RecordKey> {
        self.fields
            .values()
            .filter(|field| includes_space(&field.space))
            .flat_map(|field| field.palette.values())
            .map(|layer| self.layers[layer].material.clone())
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct TerrainField {
    pub space: SpaceKey,
    pub grid: TerrainGrid,
    pub terrain: Terrain,
    pub cell_origin: [i64; 2],
    pub palette: BTreeMap<u16, TerrainLayerKey>,
}

impl TerrainField {
    pub fn local_coordinate(&self, coordinate: [i64; 2]) -> Option<[u32; 2]> {
        let local = [
            u32::try_from(coordinate[0].checked_sub(self.cell_origin[0])?).ok()?,
            u32::try_from(coordinate[1].checked_sub(self.cell_origin[1])?).ok()?,
        ];
        (local[0] < self.terrain.dimensions[0] && local[1] < self.terrain.dimensions[1])
            .then_some(local)
    }

    pub fn absolute_coordinate(&self, local: [u32; 2]) -> Option<[i64; 2]> {
        if local[0] >= self.terrain.dimensions[0] || local[1] >= self.terrain.dimensions[1] {
            return None;
        }
        Some([
            self.cell_origin[0].checked_add(i64::from(local[0]))?,
            self.cell_origin[1].checked_add(i64::from(local[1]))?,
        ])
    }
}

#[derive(Clone, Debug)]
pub struct TerrainLayerDefinition {
    pub material: RecordKey,
    pub legacy_index: Option<u16>,
}

#[derive(Clone, Debug)]
pub struct TerrainEditorInput {
    pub package: PackageId,
    pub owned: TerrainSection,
    pub blocked_heights: BTreeMap<TerrainKey, BTreeSet<[i64; 2]>>,
    pub blocked_paint: BTreeMap<TerrainKey, BTreeSet<[i64; 2]>>,
    pub(crate) manifest: ResourceFingerprint,
    pub(crate) records: Option<ResourceFingerprint>,
    pub(crate) requires: BTreeMap<PackageId, u32>,
    earlier: BTreeMap<PackageId, u32>,
    pub(crate) receipts: Vec<(TerrainSectionMount, ResourceFingerprint)>,
    fields: BTreeMap<TerrainKey, EditableField>,
    layers: BTreeMap<TerrainLayerKey, TerrainLayerDefinition>,
}

#[derive(Clone, Debug)]
struct EditableField {
    grid: TerrainGrid,
    bounds: mundus_world::Bounds,
}

impl TerrainEditorInput {
    pub fn can_reference_layer(&self, layer: &TerrainLayerKey) -> bool {
        self.can_reference_owner(layer.origin())
    }

    pub fn can_edit_field(&self, terrain: &TerrainKey) -> bool {
        self.fields.contains_key(terrain) && self.can_reference_owner(terrain.origin())
    }

    fn can_reference_owner(&self, owner: &PackageId) -> bool {
        owner == &self.package
            || self.requires.contains_key(owner)
            || self.earlier.contains_key(owner)
    }

    pub(crate) fn with_dependencies(&self, section: &TerrainSection) -> io::Result<Self> {
        let mut next = self.clone();
        let owners = section.terrains.iter().flat_map(|field| {
            std::iter::once(field.terrain.origin()).chain(field.operations.iter().flat_map(
                |operation| {
                    match operation {
                        TerrainOperation::Paint {
                            weights: Some(weights),
                            ..
                        } => weights.as_slice(),
                        _ => &[],
                    }
                    .iter()
                    .map(|weight| weight.layer.origin())
                },
            ))
        });
        for owner in owners {
            if owner != &self.package && !next.requires.contains_key(owner) {
                let release = self.earlier.get(owner).ok_or_else(|| {
                    invalid(format!(
                        "Terrain needs {owner} before the active mod {}",
                        self.package
                    ))
                })?;
                next.requires.insert(owner.clone(), *release);
            }
        }
        Ok(next)
    }

    pub(crate) fn new(
        package: PackageId,
        manifest: ResourceFingerprint,
        requires: BTreeMap<PackageId, u32>,
    ) -> Self {
        Self {
            package,
            manifest,
            records: None,
            requires,
            earlier: BTreeMap::new(),
            owned: TerrainSection::default(),
            blocked_heights: BTreeMap::new(),
            blocked_paint: BTreeMap::new(),
            receipts: Vec::new(),
            fields: BTreeMap::new(),
            layers: BTreeMap::new(),
        }
    }

    pub(crate) fn validate_save(&self, section: &TerrainSection) -> io::Result<()> {
        if section.version != VERSION {
            return Err(invalid("unsupported terrain section version"));
        }
        let original = section_addresses(&self.owned)?;
        let next = section_addresses(section)?;
        for (channel, fields) in [
            (Channel::Height, &self.blocked_heights),
            (Channel::Paint, &self.blocked_paint),
        ] {
            for (key, coordinates) in fields {
                for &coordinate in coordinates {
                    let before = original
                        .get(key)
                        .and_then(|rows| rows.get(&(channel, coordinate)))
                        .copied();
                    let after = next
                        .get(key)
                        .and_then(|rows| rows.get(&(channel, coordinate)))
                        .copied();
                    if !same_operation(before, after) {
                        return Err(invalid(format!(
                            "{key}: a later terrain provider owns {channel:?} at {coordinate:?}"
                        )));
                    }
                }
            }
        }
        for field in &section.terrains {
            let key = &field.terrain;
            require_owner(&self.package, &self.requires, key.origin())?;
            let domain = self
                .fields
                .get(key)
                .ok_or_else(|| invalid(format!("missing writable Terrain {key}")))?;
            if field.grid != domain.grid {
                return Err(invalid(format!("{key}: incompatible writable grid")));
            }
            for operation in &field.operations {
                let before = original
                    .get(key)
                    .and_then(|rows| rows.get(&operation.address()))
                    .copied();
                if same_operation(before, Some(operation)) {
                    continue;
                }
                operation.validate(key, &self.package, &self.requires)?;
                if let TerrainOperation::Paint {
                    weights: Some(weights),
                    ..
                } = operation
                    && let Some(missing) = weights
                        .iter()
                        .find(|weight| !self.layers.contains_key(&weight.layer))
                {
                    return Err(invalid(format!(
                        "{key}: missing TerrainLayer {}",
                        missing.layer
                    )));
                }
                if let TerrainOperation::Height {
                    height: Some(height),
                    ..
                } = operation
                    && !(domain.bounds.min[1]..=domain.bounds.max[1]).contains(height)
                {
                    return Err(invalid(format!("{key}: height outside Space bounds")));
                }
            }
        }
        Ok(())
    }
}

type SectionAddresses<'a> =
    BTreeMap<&'a TerrainKey, BTreeMap<(Channel, [i64; 2]), &'a TerrainOperation>>;

fn section_addresses(section: &TerrainSection) -> io::Result<SectionAddresses<'_>> {
    let mut rows = SectionAddresses::new();
    for field in &section.terrains {
        let addresses = rows.entry(&field.terrain).or_default();
        for operation in &field.operations {
            if addresses.insert(operation.address(), operation).is_some() {
                return Err(invalid(format!(
                    "duplicate writable Terrain operation for {}",
                    field.terrain
                )));
            }
        }
    }
    Ok(rows)
}

fn same_operation(before: Option<&TerrainOperation>, after: Option<&TerrainOperation>) -> bool {
    match (before, after) {
        (
            Some(TerrainOperation::Height {
                height: Some(a), ..
            }),
            Some(TerrainOperation::Height {
                height: Some(b), ..
            }),
        ) => a.to_bits() == b.to_bits(),
        _ => before == after,
    }
}

pub(crate) struct PackageTerrainInput {
    pub sections: Vec<TerrainSectionMount>,
    pub requires: BTreeMap<PackageId, u32>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Channel {
    Cell,
    Height,
    Paint,
}

#[derive(Default)]
struct Samples {
    cells: BTreeSet<[i64; 2]>,
    heights: BTreeMap<[i64; 2], f32>,
    paints: BTreeMap<[i64; 2], Vec<TerrainWeight>>,
}

impl TerrainOperation {
    fn address(&self) -> (Channel, [i64; 2]) {
        match *self {
            Self::Cell { coordinate, .. } => (Channel::Cell, coordinate),
            Self::Height { coordinate, .. } => (Channel::Height, coordinate),
            Self::Paint { coordinate, .. } => (Channel::Paint, coordinate),
        }
    }

    fn validate(
        &self,
        terrain: &TerrainKey,
        provider: &PackageId,
        requires: &BTreeMap<PackageId, u32>,
    ) -> io::Result<()> {
        match self {
            Self::Height {
                height: Some(height),
                ..
            } if !height.is_finite() => Err(invalid(format!("{terrain}: height must be finite"))),
            Self::Paint {
                weights: Some(weights),
                ..
            } => {
                let mut sum = 0u32;
                let mut previous = None;
                for weight in weights {
                    require_owner(provider, requires, weight.layer.origin())?;
                    if weight.weight == 0 || previous.is_some_and(|key| key >= &weight.layer) {
                        return Err(invalid(format!(
                            "{terrain}: paint requires unique, ordered layers with positive weights"
                        )));
                    }
                    previous = Some(&weight.layer);
                    sum = sum
                        .checked_add(weight.weight.into())
                        .ok_or_else(|| invalid("paint weight overflow"))?;
                }
                if sum != u32::from(u16::MAX) {
                    return Err(invalid(format!(
                        "{terrain}: paint weights must sum to {}",
                        u16::MAX
                    )));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

fn require_owner(
    provider: &PackageId,
    requires: &BTreeMap<PackageId, u32>,
    owner: &PackageId,
) -> io::Result<()> {
    if provider != owner && !requires.contains_key(owner) {
        return Err(invalid(format!(
            "{provider} must declare a direct dependency on {owner}"
        )));
    }
    Ok(())
}

#[derive(Default)]
struct TerrainDefinitions {
    fields: BTreeMap<TerrainKey, TerrainDefinition>,
    layers: BTreeMap<TerrainLayerKey, TerrainLayerDefinition>,
}

struct TerrainDefinition {
    space: SpaceKey,
    grid: TerrainGrid,
    paint_layers: BTreeSet<TerrainLayerKey>,
}

fn read_definitions(records: &RecordStore) -> io::Result<TerrainDefinitions> {
    let mut defs = TerrainDefinitions::default();
    let snapshot = records.snapshot();
    for winner in snapshot.entries() {
        let ty = winner.schema.as_str();
        if winner.op == Operation::Remove || !matches!(ty, TERRAIN_SCHEMA | TERRAIN_LAYER_SCHEMA) {
            continue;
        }
        let key = snapshot.key(winner.key).expect("accepted terrain key");
        let view = records.view_winner(winner).map_err(invalid)?.fields();
        let field = |id| {
            view.field_by_id(id)
                .ok_or_else(|| invalid(format!("{key}: missing field {id}")))
        };
        let reference = |id| {
            field(id)?
                .as_reference()
                .map(|reference| reference.key())
                .ok_or_else(|| invalid(format!("{key}: expected reference field {id}")))
        };
        if ty == TERRAIN_SCHEMA {
            let origin = field(2)?
                .as_list()
                .ok_or_else(|| invalid(format!("{key}: invalid grid origin")))?;
            let component = |index| {
                origin
                    .get(index)
                    .and_then(ValueView::as_f32)
                    .ok_or_else(|| invalid(format!("{key}: invalid grid origin")))
            };
            let grid = TerrainGrid {
                origin: [component(0)?, component(1)?],
                spacing: field(3)?
                    .as_f32()
                    .ok_or_else(|| invalid(format!("{key}: invalid grid spacing")))?,
                paint_steps_per_cell: field(4)?
                    .as_u32()
                    .ok_or_else(|| invalid(format!("{key}: invalid paint steps")))?,
            };
            if !grid.origin.into_iter().all(f32::is_finite)
                || !grid.spacing.is_finite()
                || grid.spacing <= 0.0
                || grid.paint_steps_per_cell == 0
            {
                return Err(invalid(format!("{key}: invalid terrain grid")));
            }
            let space = reference(1)?.into();
            let mut paint_layers = BTreeSet::new();
            if let Some(value) = view.field_by_id(5) {
                let choices = value
                    .as_list()
                    .ok_or_else(|| invalid(format!("{key}: invalid paint layer choices")))?;
                for choice in choices.iter() {
                    let layer = choice
                        .as_reference()
                        .ok_or_else(|| invalid(format!("{key}: invalid paint layer choice")))?;
                    if !paint_layers.insert(layer.key().into()) {
                        return Err(invalid(format!(
                            "{key}: duplicate paint layer choice {}",
                            layer.key()
                        )));
                    }
                }
            }
            defs.fields.insert(
                key.into(),
                TerrainDefinition {
                    space,
                    grid,
                    paint_layers,
                },
            );
        } else {
            let material = reference(1)?;
            if !records
                .view(&material)
                .is_some_and(|record| record.schema().id.as_str() == MATERIAL_SCHEMA)
            {
                return Err(invalid(format!(
                    "{key}: missing TerrainLayer Material {material}"
                )));
            }
            let legacy_index = view
                .field_by_id(2)
                .map(|value| {
                    value
                        .as_u32()
                        .and_then(|index| u16::try_from(index).ok())
                        .ok_or_else(|| {
                            invalid(format!("{key}: legacy index outside native palette"))
                        })
                })
                .transpose()?;
            defs.layers.insert(
                key.into(),
                TerrainLayerDefinition {
                    material,
                    legacy_index,
                },
            );
        }
    }
    Ok(defs)
}

pub(crate) fn resolve(
    records: &RecordStore,
    packages: &BTreeMap<PackageId, PackageTerrainInput>,
    asset_mounts: &[Mount],
    asset_owners: &BTreeMap<PackageId, Range<usize>>,
    writable: Option<&mut TerrainEditorInput>,
    budget: u64,
) -> io::Result<(EffectiveTerrain, Vec<TerrainSectionReceipt>)> {
    let defs = read_definitions(records)?;
    if defs.fields.is_empty() && packages.is_empty() {
        return Ok((
            EffectiveTerrain {
                fields: BTreeMap::new(),
                layers: defs.layers,
                claimed_spaces: BTreeSet::new(),
            },
            Vec::new(),
        ));
    }
    let spatial = SpatialDefinitions::read(records).map_err(invalid)?;
    let mut inputs: BTreeMap<TerrainKey, Samples> = BTreeMap::new();
    let mut receipts = Vec::new();
    let mut writable = writable;
    let mut owned_fields = BTreeMap::<TerrainKey, TerrainSectionField>::new();
    let mut passed_writable = false;
    let mut reserved = 0u64;
    let snapshot = records.snapshot();
    for symbol in snapshot.load_order() {
        let provider = snapshot.package(*symbol).expect("accepted package");
        let capture = writable
            .as_deref()
            .is_some_and(|editor| editor.package == *provider);
        if let Some(editor) = writable.as_deref_mut()
            && !passed_writable
            && !capture
        {
            let release = snapshot
                .package_release(*symbol)
                .expect("accepted package release");
            editor.earlier.insert(provider.clone(), release);
        }
        let Some(package) = packages.get(provider) else {
            passed_writable |= capture;
            continue;
        };
        let range = &asset_owners[provider];
        let mut seen = BTreeSet::new();
        for descriptor in &package.sections {
            let index = range
                .start
                .checked_add(descriptor.mount)
                .filter(|index| range.contains(index))
                .ok_or_else(|| {
                    invalid(format!(
                        "{provider}: undeclared terrain mount {}",
                        descriptor.mount
                    ))
                })?;
            let vfs = Vfs::new(vec![asset_mounts[index].clone()]);
            let length = vfs.resource_len(&descriptor.key)?;
            let read =
                Vfs::range_read_memory_bound(0..length, length).expect("full terrain section");
            // JSON rows own decoded coordinates, keys and ordered fold nodes. Charge
            // against the available startup grant before materializing the section.
            let charged = length.saturating_mul(8);
            if reserved
                .saturating_add(charged)
                .saturating_add(read.verification_scratch_bytes)
                > budget
            {
                return Err(invalid(format!(
                    "{provider}: terrain sections exceed the host grant"
                )));
            }
            let body = vfs
                .read_range_exact_measured(&descriptor.key, 0..length, length)?
                .bytes;
            let section: TerrainSection = serde_json::from_slice(&body)
                .map_err(|error| invalid(format!("{provider} {}: {error}", descriptor.key)))?;
            if section.version != VERSION {
                return Err(invalid(format!(
                    "{provider}: unsupported terrain section version {}",
                    section.version
                )));
            }
            let fingerprint = if vfs.is_packed_snapshot() {
                vfs.resource_fingerprint(&descriptor.key, 0)?.fingerprint
            } else {
                ResourceFingerprint::from_bytes(&body)
            };
            if let Some(editor) = writable.as_deref_mut().filter(|_| capture) {
                editor.receipts.push((descriptor.clone(), fingerprint));
            }
            receipts.push(TerrainSectionReceipt {
                mount: index,
                key: descriptor.key.clone(),
                fingerprint,
            });
            reserved = reserved.saturating_add(charged);
            for field in section.terrains {
                let key = &field.terrain;
                require_owner(provider, &package.requires, key.origin())?;
                let definition = defs
                    .fields
                    .get(key)
                    .ok_or_else(|| invalid(format!("{provider}: missing Terrain {key}")))?;
                if field.grid != definition.grid {
                    return Err(invalid(format!(
                        "{provider}: incompatible grid for Terrain {key}"
                    )));
                }
                let samples = inputs.entry(key.clone()).or_default();
                for operation in &field.operations {
                    if !seen.insert((key.clone(), operation.address())) {
                        return Err(invalid(format!(
                            "{provider}: duplicate terrain operation for {key} at {:?}",
                            operation.address()
                        )));
                    }
                    operation.validate(key, provider, &package.requires)?;
                    if let Some(editor) = writable.as_deref_mut().filter(|_| passed_writable) {
                        let (channel, coordinate) = operation.address();
                        match channel {
                            Channel::Height => editor
                                .blocked_heights
                                .entry(key.clone())
                                .or_default()
                                .insert(coordinate),
                            Channel::Paint => editor
                                .blocked_paint
                                .entry(key.clone())
                                .or_default()
                                .insert(coordinate),
                            Channel::Cell => false,
                        };
                    }
                    samples.apply(operation);
                }
                if capture {
                    use std::collections::btree_map::Entry;
                    match owned_fields.entry(key.clone()) {
                        Entry::Vacant(slot) => {
                            slot.insert(field);
                        }
                        Entry::Occupied(mut slot) => {
                            slot.get_mut().operations.extend(field.operations)
                        }
                    }
                }
            }
        }
        passed_writable |= capture;
    }
    if let Some(editor) = writable.as_deref_mut() {
        editor.layers.clone_from(&defs.layers);
        editor.owned.terrains = owned_fields.into_values().collect();
    }

    let editor_choices: Vec<_> = writable
        .as_deref()
        .map(|editor| {
            defs.layers
                .iter()
                .filter(|(layer, definition)| {
                    layer.origin() == &editor.package
                        && records
                            .view(&definition.material)
                            .is_some_and(|view| Material::terrain_color(view).is_ok())
                })
                .map(|(layer, _)| layer.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut effective = EffectiveTerrain {
        fields: BTreeMap::new(),
        layers: defs.layers,
        claimed_spaces: BTreeSet::new(),
    };
    for (key, definition) in defs.fields {
        let TerrainDefinition {
            space,
            grid,
            paint_layers,
        } = definition;
        if !effective.claimed_spaces.insert(space.clone()) {
            return Err(invalid(format!(
                "{key}: more than one live Terrain claims Space {space}"
            )));
        }
        let space_bounds = spatial
            .spaces
            .get(&space)
            .ok_or_else(|| invalid(format!("{key}: missing Space {space}")))?
            .bounds;
        let mut writable_choices = &[][..];
        if let Some(editor) = writable.as_deref_mut() {
            editor.fields.insert(
                key.clone(),
                EditableField {
                    grid,
                    bounds: space_bounds,
                },
            );
            if editor.can_edit_field(&key) {
                writable_choices = editor_choices.as_slice();
            }
        }
        for layer in &paint_layers {
            if !effective.layers.contains_key(layer) {
                return Err(invalid(format!(
                    "{key}: missing paint layer choice {layer}"
                )));
            }
        }
        let Some(samples) = inputs.remove(&key) else {
            continue;
        };
        let Some((terrain, cell_origin, palette)) = samples.finish(
            &key,
            grid,
            &effective.layers,
            paint_layers,
            writable_choices,
            budget.saturating_sub(reserved),
        )?
        else {
            continue;
        };
        terrain.validate().map_err(invalid)?;
        terrain
            .check_bounds(&Space {
                id: space.to_string(),
                scene: String::new(),
                bounds: space_bounds,
            })
            .map_err(invalid)?;
        let bytes = (terrain.samples.len() as u64)
            .saturating_mul(std::mem::size_of::<TerrainSample>() as u64);
        reserved = reserved.saturating_add(bytes);
        effective.fields.insert(
            key,
            TerrainField {
                space,
                grid,
                terrain,
                cell_origin,
                palette,
            },
        );
    }
    Ok((effective, receipts))
}

type NativePalette = BTreeMap<u16, TerrainLayerKey>;
type LayerIndices = BTreeMap<TerrainLayerKey, u16>;

fn extend_palette<'a>(
    palette: &mut NativePalette,
    indices: &mut LayerIndices,
    layers: impl Iterator<Item = (&'a TerrainLayerKey, &'a TerrainLayerDefinition)> + Clone,
) -> io::Result<()> {
    for (key, layer) in layers.clone() {
        if indices.contains_key(key) {
            continue;
        }
        if let Some(index) = layer.legacy_index {
            if palette.insert(index, key.clone()).is_some() {
                return Err(invalid(format!(
                    "{key}: duplicate legacy terrain palette index {index}"
                )));
            }
            indices.insert(key.clone(), index);
        }
    }
    for (key, layer) in layers {
        if layer.legacy_index.is_none() && !indices.contains_key(key) {
            // Salt the initial slot by identity so adding or disabling
            // unrelated layers does not normally renumber a paint sample.
            let key_text = key.to_string();
            let digest =
                blake3::derive_key("mundus-cook/terrain-palette-slot/v1", key_text.as_bytes());
            let preferred = u16::from_le_bytes([digest[0], digest[1]]);
            let index = (0..=u16::MAX)
                .map(|offset| preferred.wrapping_add(offset))
                .find(|index| !palette.contains_key(index))
                .ok_or_else(|| invalid("terrain palette exceeds native u16 slots"))?;
            palette.insert(index, key.clone());
            indices.insert(key.clone(), index);
        }
    }
    Ok(())
}

impl Samples {
    fn apply(&mut self, operation: &TerrainOperation) {
        match operation {
            TerrainOperation::Cell {
                coordinate,
                present: true,
            } => {
                self.cells.insert(*coordinate);
            }
            TerrainOperation::Cell {
                coordinate,
                present: false,
            } => {
                self.cells.remove(coordinate);
            }
            TerrainOperation::Height {
                coordinate,
                height: Some(height),
            } => {
                self.heights.insert(*coordinate, *height);
            }
            TerrainOperation::Height {
                coordinate,
                height: None,
            } => {
                self.heights.remove(coordinate);
            }
            TerrainOperation::Paint {
                coordinate,
                weights: Some(weights),
            } => {
                self.paints.insert(*coordinate, weights.clone());
            }
            TerrainOperation::Paint {
                coordinate,
                weights: None,
            } => {
                self.paints.remove(coordinate);
            }
        }
    }

    fn finish(
        self,
        key: &TerrainKey,
        grid: TerrainGrid,
        layers: &BTreeMap<TerrainLayerKey, TerrainLayerDefinition>,
        mut choices: BTreeSet<TerrainLayerKey>,
        editor_choices: &[TerrainLayerKey],
        budget: u64,
    ) -> io::Result<Option<(Terrain, [i64; 2], NativePalette)>> {
        let Some(first) = self.cells.first().copied() else {
            return Ok(None);
        };
        let (min, max) = self
            .cells
            .iter()
            .fold((first, first), |(min, max), &[x, z]| {
                (
                    [min[0].min(x), min[1].min(z)],
                    [max[0].max(x), max[1].max(z)],
                )
            });
        let length = |axis: usize| {
            max[axis]
                .checked_sub(min[axis])
                .and_then(|delta| delta.checked_add(2))
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| invalid(format!("{key}: terrain dimensions overflow")))
        };
        let [width, depth] = [length(0)?, length(1)?];
        let covered = u64::from(width - 1) * u64::from(depth - 1);
        if covered != self.cells.len() as u64 {
            return Err(invalid(format!(
                "{key}: selected cells require rectangular native coverage"
            )));
        }
        if grid.paint_steps_per_cell != 1 {
            return Err(invalid(format!(
                "{key}: native terrain requires one categorical paint sample per height step"
            )));
        }
        let last = [
            max[0]
                .checked_add(1)
                .ok_or_else(|| invalid("terrain X overflow"))?,
            max[1]
                .checked_add(1)
                .ok_or_else(|| invalid("terrain Z overflow"))?,
        ];
        for (&[x, z], paint) in self.paints.range([min[0], i64::MIN]..=[last[0], i64::MAX]) {
            if !(min[1]..=last[1]).contains(&z) {
                continue;
            }
            let [paint] = paint.as_slice() else {
                return Err(invalid(format!(
                    "{key}: native terrain requires categorical paint at {:?}",
                    [x, z]
                )));
            };
            if !layers.contains_key(&paint.layer) {
                return Err(invalid(format!(
                    "{key}: missing TerrainLayer {} at {:?}",
                    paint.layer,
                    [x, z]
                )));
            }
            choices.insert(paint.layer.clone());
        }
        let mut palette = BTreeMap::new();
        let mut indices = BTreeMap::new();
        extend_palette(
            &mut palette,
            &mut indices,
            choices.iter().map(|layer| (layer, &layers[layer])),
        )?;
        // Adding author-only choices must leave every published game slot in place.
        extend_palette(
            &mut palette,
            &mut indices,
            editor_choices.iter().map(|layer| (layer, &layers[layer])),
        )?;

        let count = u64::from(width) * u64::from(depth);
        if count.saturating_mul(std::mem::size_of::<TerrainSample>() as u64) > budget {
            return Err(invalid(format!(
                "{key}: terrain projection exceeds the host grant"
            )));
        }
        let count = usize::try_from(count).map_err(invalid)?;
        let mut samples = Vec::new();
        samples.try_reserve_exact(count).map_err(invalid)?;
        for z in 0..depth {
            for x in 0..width {
                let coordinate = [
                    min[0]
                        .checked_add(i64::from(x))
                        .ok_or_else(|| invalid("terrain X overflow"))?,
                    min[1]
                        .checked_add(i64::from(z))
                        .ok_or_else(|| invalid("terrain Z overflow"))?,
                ];
                let height = *self.heights.get(&coordinate).ok_or_else(|| {
                    invalid(format!("{key}: missing covered height {coordinate:?}"))
                })?;
                let paint = self.paints.get(&coordinate).ok_or_else(|| {
                    invalid(format!("{key}: missing covered paint {coordinate:?}"))
                })?;
                let [paint] = paint.as_slice() else {
                    return Err(invalid(format!(
                        "{key}: native terrain requires categorical paint at {coordinate:?}"
                    )));
                };
                samples.push(TerrainSample {
                    height,
                    material: *indices.get(&paint.layer).ok_or_else(|| {
                        invalid(format!(
                            "{key}: missing TerrainLayer {} at {coordinate:?}",
                            paint.layer
                        ))
                    })?,
                });
            }
        }
        let world_origin = |axis: usize| {
            (f64::from(grid.origin[axis]) + min[axis] as f64 * f64::from(grid.spacing)) as f32
        };
        Ok(Some((
            Terrain {
                origin: [world_origin(0), world_origin(1)],
                spacing: grid.spacing,
                dimensions: [width, depth],
                samples,
            },
            min,
            palette,
        )))
    }
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests;
