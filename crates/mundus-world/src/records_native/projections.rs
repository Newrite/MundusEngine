use std::collections::BTreeMap;

use mundus_records::{RecordType, RecordView, ReferenceView, StructView, ValueView};

use super::{BASE_OBJECT_SCHEMA, MATERIAL_SCHEMA, TEXTURE_SCHEMA};
use crate::{BaseAlpha, Primitive, TextureFormat, valid_color, validate_payload_key};

/// Renderer-owned bindings for a complete native surface.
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
    /// Resolve the sRGB tint supported by the native terrain surface.
    pub fn terrain_color(view: RecordView<'a>) -> Result<[f32; 3], String> {
        let material = Self::project(view)?;
        if !valid_color(material.color)
            || !material.alpha.is_opaque()
            || material.base_color_texture.is_some()
            || material.normal_texture.is_some()
            || material.metallic_roughness_texture.is_some()
        {
            return Err("requires an opaque untextured color".into());
        }
        Ok(material.color)
    }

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

/// Authored geometry of a placeable object. Mesh keys resolve through the VFS.
pub enum ObjectGeometry<'a> {
    Mesh { key: &'a str },
    Model { model: ReferenceView<'a> },
    Primitive { primitive: Primitive },
}

/// Borrow an object's complete visual definition from an accepted snapshot.
pub struct ObjectDefinition<'a> {
    pub geometry: ObjectGeometry<'a>,
    pub material: Option<ReferenceView<'a>>,
    pub tiers: BTreeMap<usize, ReferenceView<'a>>,
    pub base_color_overrides: BTreeMap<&'a str, ReferenceView<'a>>,
}

impl RecordType for ObjectDefinition<'_> {
    const SCHEMA: &'static str = BASE_OBJECT_SCHEMA;
    const VERSION: u32 = 4;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

impl<'a> ObjectDefinition<'a> {
    /// Validate the shape of the visual definition without acquiring its resources.
    pub fn project(view: RecordView<'a>) -> Result<Self, String> {
        view.require_binding::<Self>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        let visual = required(fields, 6, "visual", ValueView::as_struct)?;
        check_fields(fields, &[6], "object definition")?;
        check_fields(visual, &[1, 2, 3, 5], "visual")?;
        let geometry = project_geometry(required(visual, 1, "geometry", ValueView::as_struct)?)?;
        let material = optional(visual, 2, "material", ValueView::as_reference)?;
        let mut base_color_overrides = BTreeMap::new();
        for item in optional(visual, 5, "baseColorOverrides", ValueView::as_list)?
            .into_iter()
            .flat_map(|list| list.iter())
        {
            let fields = item
                .as_struct()
                .ok_or("baseColorOverrides must contain structs")?;
            check_fields(fields, &[1, 2], "baseColorOverrides item")?;
            let slot = required(fields, 1, "slot", ValueView::as_str)?;
            let texture = required(fields, 2, "texture", ValueView::as_reference)?;
            if slot.trim().is_empty() || base_color_overrides.insert(slot, texture).is_some() {
                return Err(format!(
                    "invalid or duplicate baseColor override for slot {slot:?}"
                ));
            }
        }
        if !matches!(geometry, ObjectGeometry::Model { .. }) {
            if material.is_none() {
                return Err("mesh and primitive geometry require an explicit Material".into());
            }
            if !base_color_overrides.is_empty() {
                return Err("baseColorOverrides require model geometry".into());
            }
        }
        let mut tiers = BTreeMap::new();
        for tier in optional(visual, 3, "tiers", ValueView::as_list)?
            .into_iter()
            .flat_map(|tiers| tiers.iter())
        {
            let tier = tier.as_struct().ok_or("tiers must contain structs")?;
            check_fields(tier, &[1, 2], "tier material binding")?;
            let level = required(tier, 1, "level", ValueView::as_u32)? as usize;
            let reference = required(tier, 2, "material", ValueView::as_reference)?;
            if level == 0 || tiers.insert(level, reference).is_some() {
                return Err("tiers must contain distinct nonzero levels".into());
            }
        }
        Ok(Self {
            geometry,
            material,
            tiers,
            base_color_overrides,
        })
    }
}

fn project_geometry(fields: StructView<'_>) -> Result<ObjectGeometry<'_>, String> {
    let kind = required(fields, 1, "kind", ValueView::as_str)?;
    let primitive = match kind {
        "mesh" => {
            check_fields(fields, &[1, 2], kind)?;
            let key = required(fields, 2, "mesh", ValueView::as_str)?;
            validate_payload_key(key, ".mesh").map_err(|error| error.to_string())?;
            return Ok(ObjectGeometry::Mesh { key });
        }
        "model" => {
            check_fields(fields, &[1, 6], kind)?;
            let model = required(fields, 6, "model", ValueView::as_reference)?;
            return Ok(ObjectGeometry::Model { model });
        }
        "box" => {
            check_fields(fields, &[1, 3], kind)?;
            let size = required(fields, 3, "sizeMeters", ValueView::as_list)?;
            let (Some(x), Some(y), Some(z), 3) =
                (size.get(0), size.get(1), size.get(2), size.len())
            else {
                return Err("sizeMeters must contain exactly three dimensions".into());
            };
            let dimension =
                |value: ValueView<'_>| value.as_f32().ok_or("sizeMeters dimensions must be f32");
            Primitive::Box {
                size: [dimension(x)?, dimension(y)?, dimension(z)?],
            }
        }
        "sphere" => {
            check_fields(fields, &[1, 4], kind)?;
            Primitive::Sphere {
                radius: required(fields, 4, "radiusMeters", ValueView::as_f32)?,
            }
        }
        "cylinder" => {
            check_fields(fields, &[1, 4, 5], kind)?;
            Primitive::Cylinder {
                radius: required(fields, 4, "radiusMeters", ValueView::as_f32)?,
                height: required(fields, 5, "heightMeters", ValueView::as_f32)?,
            }
        }
        _ => return Err(format!("unknown geometry kind {kind}")),
    };
    if !primitive.is_valid() {
        return Err(format!("{kind} dimensions must be finite and positive"));
    }
    Ok(ObjectGeometry::Primitive { primitive })
}

fn check_fields(fields: StructView<'_>, allowed: &[u16], path: &str) -> Result<(), String> {
    if let Some((field, _)) = fields
        .entries()
        .find(|(field, _)| !allowed.contains(&field.id))
    {
        return Err(format!("unexpected field {} for {path}", field.name));
    }
    Ok(())
}

/// A texture resource address and its intended interpretation.
pub struct Texture<'a> {
    pub image: ReferenceView<'a>,
    pub interpretation: TextureFormat,
}

impl RecordType for Texture<'_> {
    const SCHEMA: &'static str = TEXTURE_SCHEMA;
    const VERSION: u32 = 3;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

impl<'a> Texture<'a> {
    pub(super) fn project(view: RecordView<'a>) -> Result<Self, String> {
        view.require_binding::<Self>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        check_fields(fields, &[4, 5], "texture")?;
        let interpretation =
            texture_format(required(fields, 4, "interpretation", ValueView::as_str)?)?;
        let image = required(fields, 5, "image", ValueView::as_reference)?;
        Ok(Self {
            image,
            interpretation,
        })
    }
}

pub(super) fn texture_format(value: &str) -> Result<TextureFormat, String> {
    match value {
        "base_color_srgb" => Ok(TextureFormat::BaseColorSrgb),
        "normal_xy" => Ok(TextureFormat::NormalXy),
        "metallic_roughness" => Ok(TextureFormat::MetallicRoughness),
        value => Err(format!("unknown texture interpretation {value}")),
    }
}

pub(super) fn required<'a, T>(
    fields: StructView<'a>,
    id: u16,
    name: &str,
    read: impl FnOnce(ValueView<'a>) -> Option<T>,
) -> Result<T, String> {
    optional(fields, id, name, read)?.ok_or_else(|| format!("missing field {name}"))
}

pub(super) fn optional<'a, T>(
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
