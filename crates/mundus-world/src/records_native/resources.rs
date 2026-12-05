use std::collections::{BTreeMap, BTreeSet};

use mundus_records::{
    Operation, PackageId, RecordKey, RecordType, RecordView, ValueView, storage::RecordStore,
};

use super::{
    IMAGE_SCHEMA, MODEL_SCHEMA,
    projections::{optional, required, texture_format},
};
use crate::{BaseAlpha, Bounds, TextureFormat, validate_payload_key};

/// A Model export from the active Records profile.
pub struct ModelSource {
    pub package: PackageId,
    pub payload: String,
    pub images: BTreeMap<String, RecordKey>,
}

/// An Image export and the source encoding needed for preparation.
pub struct ImageSource {
    pub package: PackageId,
    pub payload: String,
    pub interpretation: TextureFormat,
    pub prepared: bool,
}

#[derive(Default)]
pub struct ResourceDefinitions {
    pub models: BTreeMap<RecordKey, ModelSource>,
    pub images: BTreeMap<RecordKey, ImageSource>,
    pub public_paths: BTreeMap<RecordKey, String>,
}

/// Prepared bindings use the same validated technical descriptor keys as other
/// compiled meshes and textures, without making those keys author-visible IDs.
#[derive(Clone, Default)]
pub struct ResourceBindings {
    pub models: BTreeMap<RecordKey, PreparedModel>,
    pub image_textures: BTreeMap<RecordKey, String>,
    /// Material records reached by the selected world's terrain palettes.
    pub terrain_materials: BTreeSet<RecordKey>,
}

#[derive(Clone)]
pub struct PreparedModel {
    pub slots: Vec<PreparedModelSlot>,
    pub bounds: Bounds,
}

#[derive(Clone)]
pub struct PreparedModelSlot {
    pub mesh: String,
    pub slot: Option<String>,
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub base_color_texture: Option<String>,
    pub metallic_roughness_texture: Option<String>,
}

struct ModelSchema;

impl RecordType for ModelSchema {
    const SCHEMA: &'static str = MODEL_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

pub(super) struct Image<'a> {
    pub payload: &'a str,
    pub public_path: &'a str,
    pub interpretation: TextureFormat,
    pub prepared: bool,
}

impl RecordType for Image<'_> {
    const SCHEMA: &'static str = IMAGE_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

impl<'a> Image<'a> {
    pub fn project(view: RecordView<'a>) -> Result<Self, String> {
        view.require_binding::<Self>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        let payload = required(fields, 1, "payload", ValueView::as_str)?;
        let public_path = optional(fields, 2, "publicPath", ValueView::as_str)?.unwrap_or(payload);
        let interpretation =
            texture_format(required(fields, 3, "interpretation", ValueView::as_str)?)?;
        let prepared = optional(fields, 4, "prepared", ValueView::as_bool)?.unwrap_or_default();
        let extension = if prepared {
            interpretation.extension()
        } else {
            ".png"
        };
        check_paths(payload, public_path, extension)?;
        if prepared && payload != public_path {
            return Err("precompiled Image publicPath must match its payload".into());
        }
        Ok(Self {
            payload,
            public_path,
            interpretation,
            prepared,
        })
    }
}

impl ModelSource {
    fn project(view: RecordView<'_>, package: PackageId) -> Result<(Self, &str), String> {
        view.require_binding::<ModelSchema>()
            .map_err(|error| error.to_string())?;
        let fields = view.fields();
        let payload = required(fields, 1, "payload", ValueView::as_str)?;
        let public_path = optional(fields, 2, "publicPath", ValueView::as_str)?.unwrap_or(payload);
        check_paths(payload, public_path, ".glb")?;
        let mut images = BTreeMap::new();
        for binding in optional(fields, 3, "images", ValueView::as_list)?
            .into_iter()
            .flat_map(|list| list.iter())
        {
            let binding = binding.as_struct().ok_or("images must contain structs")?;
            let uri = required(binding, 1, "uri", ValueView::as_str)?;
            let image = required(binding, 2, "image", ValueView::as_reference)?.key();
            if uri.trim().is_empty() || images.insert(uri.to_owned(), image).is_some() {
                return Err(format!("invalid or duplicate Model image URI {uri:?}"));
            }
        }
        Ok((
            Self {
                package,
                payload: payload.to_owned(),
                images,
            },
            public_path,
        ))
    }
}

fn check_paths(payload: &str, public_path: &str, extension: &str) -> Result<(), String> {
    validate_payload_key(payload, extension).map_err(|error| error.to_string())?;
    validate_payload_key(public_path, extension).map_err(|error| error.to_string())
}

/// Collect the resource exports with their winning providers for package-local
/// reads. Record keys stay stable across overrides and technical preparations.
pub fn resource_definitions(store: &RecordStore) -> Result<ResourceDefinitions, String> {
    let snapshot = store.snapshot();
    let mut definitions = ResourceDefinitions::default();
    let mut public_paths = BTreeMap::new();
    for winner in snapshot.entries() {
        if !matches!(winner.schema.as_str(), MODEL_SCHEMA | IMAGE_SCHEMA)
            || winner.op != Operation::Put
        {
            continue;
        }
        let key = snapshot.key(winner.key).expect("indexed resource key");
        let package = snapshot
            .package(winner.provider)
            .expect("indexed resource provider");
        let context = |error| format!("{key} from {package}: {error}");
        let view = store
            .view_winner(winner)
            .map_err(|error| context(error.to_string()))?;
        let public_path = if winner.schema.as_str() == MODEL_SCHEMA {
            let (model, path) = ModelSource::project(view, package.clone()).map_err(context)?;
            definitions.models.insert(key.clone(), model);
            path
        } else {
            let image = Image::project(view).map_err(context)?;
            definitions.images.insert(
                key.clone(),
                ImageSource {
                    package: package.clone(),
                    payload: image.payload.to_owned(),
                    interpretation: image.interpretation,
                    prepared: image.prepared,
                },
            );
            image.public_path
        };
        public_paths.insert(key, (public_path.to_owned(), package.clone()));
    }
    // Include hidden origins and all intervening Puts. A Remove only suppresses
    // use of the export, it cannot free the public name for a different key.
    store
        .visit_overridden_puts(&[MODEL_SCHEMA, IMAGE_SCHEMA], |key, package, view| {
            use mundus_records::storage::StorageError;
            let fields = view.fields();
            let invalid = |e: String| StorageError::Invalid(format!("{key} from {package}: {e}"));
            let payload = required(fields, 1, "payload", ValueView::as_str).map_err(invalid)?;
            let path = optional(fields, 2, "publicPath", ValueView::as_str)
                .map_err(invalid)?
                .unwrap_or(payload);
            mundus_vfs::validate_key(path).map_err(|error| invalid(error.to_string()))?;
            let (assigned, assigned_package) = public_paths
                .entry(key.clone())
                .or_insert_with(|| (path.to_owned(), package.clone()));
            if assigned != path {
                return Err(invalid(format!(
                    "public path changed between {assigned:?} and {path:?} \
                     (provided by {assigned_package} and {package}, respectively)"
                )));
            }
            Ok(())
        })
        .map_err(|error| error.to_string())?;
    let mut owners = BTreeMap::new();
    for (key, (path, _)) in &public_paths {
        if let Some(other) = owners.insert(path, key) {
            return Err(format!(
                "public path {path} is registered by both {other} and {key}"
            ));
        }
    }
    definitions.public_paths = public_paths
        .into_iter()
        .map(|(key, (path, _))| (key, path))
        .collect();
    Ok(definitions)
}
