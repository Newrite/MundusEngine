use std::collections::BTreeSet;

use mundus_records::{RecordType, RecordView, ReferenceView, StructView, ValueView};

use super::{BASE_OBJECT_SCHEMA, MATERIAL_SCHEMA, TEXTURE_SCHEMA, validate_export_ids};
use crate::BaseAlpha;

/// Renderer-owned bindings for a complete World V8 surface.
pub struct Material<'a> {
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub base_color_texture: Option<ReferenceView<'a>>,
    pub normal_texture: Option<ReferenceView<'a>>,
    pub metallic_roughness_texture: Option<ReferenceView<'a>>,
}

impl RecordType for Material<'_> {
    const SCHEMA: &'static str = MATERIAL_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

impl<'a> Material<'a> {
    pub(super) fn project(view: RecordView<'a>) -> Result<Self, String> {
        view.require_binding::<Self>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        let values = required(fields, 1, "color", ValueView::as_list)?;
        let [red, green, blue] = match (values.get(0), values.get(1), values.get(2)) {
            (Some(red), Some(green), Some(blue)) if values.len() == 3 => [red, green, blue],
            _ => return Err("material color must have three channels".into()),
        };
        let channel =
            |value: ValueView<'_>| value.as_f32().ok_or("material color channels must be f32");
        let alpha = optional(fields, 2, "alpha", ValueView::as_struct)?
            .map(project_alpha)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            color: [channel(red)?, channel(green)?, channel(blue)?],
            alpha,
            base_color_texture: optional(fields, 3, "baseColorTexture", ValueView::as_reference)?,
            normal_texture: optional(fields, 4, "normalTexture", ValueView::as_reference)?,
            metallic_roughness_texture: optional(
                fields,
                5,
                "metallicRoughnessTexture",
                ValueView::as_reference,
            )?,
        })
    }
}

fn project_alpha(fields: StructView<'_>) -> Result<BaseAlpha, String> {
    let mode = required(fields, 1, "mode", ValueView::as_str)?;
    let (parameter, alpha) = match mode {
        "opaque" => (None, BaseAlpha::Opaque {}),
        "mask" => (
            Some(2),
            BaseAlpha::Mask {
                cutoff: required(fields, 2, "cutoff", ValueView::as_f32)?,
            },
        ),
        "blend" => (
            Some(3),
            BaseAlpha::Blend {
                opacity: required(fields, 3, "opacity", ValueView::as_f32)?,
            },
        ),
        _ => return Err(format!("unknown material alpha mode {mode}")),
    };
    if let Some((extra, _)) = fields
        .entries()
        .find(|(field, _)| field.id != 1 && Some(field.id) != parameter)
    {
        return Err(format!(
            "unexpected field {} for material alpha mode {mode}",
            extra.name
        ));
    }
    Ok(alpha)
}

/// Stable companion address of a native V8 base and its authored bindings.
pub struct BaseObjectExport<'a> {
    pub world: &'a str,
    pub legacy_id: &'a str,
    pub(super) bindings: Vec<(usize, ReferenceView<'a>)>,
}

impl RecordType for BaseObjectExport<'_> {
    const SCHEMA: &'static str = BASE_OBJECT_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

impl<'a> BaseObjectExport<'a> {
    pub(super) fn project(view: RecordView<'a>) -> Result<Self, String> {
        view.require_binding::<Self>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        let world = required(fields, 1, "world", ValueView::as_str)?;
        let legacy_id = required(fields, 2, "legacyId", ValueView::as_str)?;
        validate_export_ids(world, legacy_id)?;
        let stock = optional(fields, 3, "material", ValueView::as_reference)?;
        let tiers = optional(fields, 4, "tierNumbers", ValueView::as_list)?;
        let materials = optional(fields, 5, "tierMaterials", ValueView::as_list)?;
        let tier_count = tiers.map_or(0, |tiers| tiers.len());
        if tier_count != materials.map_or(0, |materials| materials.len()) {
            return Err("tierNumbers and tierMaterials must have equal lengths".into());
        }
        let mut bindings = Vec::with_capacity(tier_count + usize::from(stock.is_some()));
        bindings.extend(stock.map(|reference| (0, reference)));
        let mut used_tiers = BTreeSet::new();
        for (number, material) in tiers
            .into_iter()
            .flat_map(|tiers| tiers.iter())
            .zip(materials.into_iter().flat_map(|materials| materials.iter()))
        {
            let number = number.as_u32().ok_or("tierNumbers entries must be u32")? as usize;
            if number == 0 || !used_tiers.insert(number) {
                return Err("tierNumbers must contain distinct nonzero tier numbers".into());
            }
            let material = material
                .as_reference()
                .ok_or("tierMaterials entries must be references")?;
            bindings.push((number, material));
        }
        Ok(Self {
            world,
            legacy_id,
            bindings,
        })
    }
}

/// Stable companion address of a native V8 texture descriptor.
pub struct TextureExport<'a> {
    pub world: &'a str,
    pub legacy_id: &'a str,
}

impl RecordType for TextureExport<'_> {
    const SCHEMA: &'static str = TEXTURE_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

impl<'a> TextureExport<'a> {
    pub(super) fn project(view: RecordView<'a>) -> Result<Self, String> {
        view.require_binding::<Self>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        let world = required(fields, 1, "world", ValueView::as_str)?;
        let legacy_id = required(fields, 2, "legacyId", ValueView::as_str)?;
        validate_export_ids(world, legacy_id)?;
        Ok(Self { world, legacy_id })
    }
}

fn required<'a, T>(
    fields: StructView<'a>,
    id: u16,
    name: &str,
    read: impl FnOnce(ValueView<'a>) -> Option<T>,
) -> Result<T, String> {
    optional(fields, id, name, read)?.ok_or_else(|| format!("missing field {name}"))
}

fn optional<'a, T>(
    fields: StructView<'a>,
    id: u16,
    name: &str,
    read: impl FnOnce(ValueView<'a>) -> Option<T>,
) -> Result<Option<T>, String> {
    fields
        .field_by_id_with_default(id)
        .map(|value| read(value).ok_or_else(|| format!("unexpected type for field {name}")))
        .transpose()
}
