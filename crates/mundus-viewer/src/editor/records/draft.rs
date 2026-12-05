use bevy_egui::egui;
use mundus_records::{
    COMPONENTS_FIELD, DeclaredReference, Field, FieldKind, Operation, PackageId, RecordKey,
    Registry, Schema, SchemaId, SchemaKind,
    storage::{OperationDocument, RecordStore, RecordVersion, parse_field_value},
};
use serde_json::{Map, Value};

pub(super) struct RecordDetail {
    pub(super) versions: Vec<RecordVersion>,
    source: Option<usize>,
    pub(super) fields: Option<Vec<FieldDraft>>,
    pub(super) components: Vec<ComponentDraft>,
    pub(super) references: Vec<DeclaredReference>,
}

impl RecordDetail {
    pub(super) fn open(
        store: &RecordStore,
        key: &RecordKey,
        target: Option<&PackageId>,
    ) -> Result<Self, String> {
        let versions = store
            .record_versions(key)
            .map_err(|error| error.to_string())?;
        let source = target
            .and_then(|target| {
                versions
                    .iter()
                    .position(|version| &version.provider == target)
            })
            .or_else(|| versions.len().checked_sub(1));
        let mut detail = Self {
            versions,
            source,
            fields: None,
            components: Vec::new(),
            references: Vec::new(),
        };
        let Some(version) = source.map(|source| &detail.versions[source]) else {
            return Ok(detail);
        };
        let operation = &version.operation;
        let Some(body) = &operation.value else {
            return Ok(detail);
        };
        let registry = store.registry();
        let (_, schema) = registry
            .require(operation.schema.as_str(), operation.version)
            .map_err(|error| error.to_string())?;
        detail.fields = Some(drafts(&schema.fields, body));
        if let Some(components) = body.get(COMPONENTS_FIELD).and_then(Value::as_object) {
            for (id, body) in components {
                let schema = registry.get(id).expect("accepted component");
                detail.components.push(ComponentDraft {
                    id: schema.id.clone(),
                    version: schema.version,
                    fields: drafts(&schema.fields, body),
                });
            }
        }
        let snapshot = store.snapshot();
        if let Some(candidate) = snapshot
            .packed_key(key)
            .and_then(|packed| snapshot.chain(packed))
            .and_then(|chain| source.and_then(|source| chain.get(source)))
        {
            detail
                .references
                .extend(candidate.references.iter().map(|link| {
                    DeclaredReference {
                        field: link.field,
                        target: snapshot
                            .key(link.target)
                            .expect("accepted reference origin"),
                        target_schema: link.target_schema.clone(),
                        path: link.path.clone(),
                    }
                }));
        }
        Ok(detail)
    }

    pub(super) fn source(&self) -> Option<&RecordVersion> {
        self.source.map(|index| &self.versions[index])
    }

    pub(super) fn effective(&self) -> Option<&RecordVersion> {
        self.versions.last()
    }

    pub(super) fn changed(&self) -> bool {
        self.fields
            .as_ref()
            .is_some_and(|fields| fields.iter().any(FieldDraft::changed))
            || self.components.iter().any(ComponentDraft::changed)
    }

    pub(super) fn draft_value(&self) -> Result<Value, String> {
        let fields = self
            .fields
            .as_ref()
            .ok_or("Record has no editable fields")?;
        let mut object = field_values(fields)?;
        if !self.components.is_empty() {
            let mut components = Map::new();
            for component in &self.components {
                components.insert(
                    component.id.to_string(),
                    Value::Object(field_values(&component.fields)?),
                );
            }
            object.insert(COMPONENTS_FIELD.into(), Value::Object(components));
        }
        Ok(Value::Object(object))
    }

    pub(super) fn draft_operation(&self) -> Result<OperationDocument, String> {
        let mut operation = self.source().ok_or("Record missing")?.operation.clone();
        if operation.op == Operation::Put {
            operation.value = Some(self.draft_value()?);
        }
        Ok(operation)
    }

    pub(super) fn set_field(&mut self, name: &str, value: &Value) -> Result<(), String> {
        let field = self
            .fields
            .as_mut()
            .and_then(|fields| {
                fields
                    .iter_mut()
                    .find(|field| field.field.name.as_ref() == name)
            })
            .ok_or_else(|| format!("Record has no field {name}"))?;
        field.included = true;
        field.text = field_text(&field.field.kind, value);
        Ok(())
    }
}

pub(super) struct ComponentDraft {
    id: SchemaId,
    version: u32,
    fields: Vec<FieldDraft>,
}

impl ComponentDraft {
    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        ui.collapsing(format!("{} v{}", self.id, self.version), |ui| {
            for field in &mut self.fields {
                field.show(ui);
            }
        });
    }

    pub(super) fn changed(&self) -> bool {
        self.fields.iter().any(FieldDraft::changed)
    }
}

fn drafts(fields: &[Field], body: &Value) -> Vec<FieldDraft> {
    fields
        .iter()
        .map(|field| FieldDraft::new(field.clone(), body.get(field.name.as_ref()).cloned()))
        .collect()
}

fn field_values(fields: &[FieldDraft]) -> Result<Map<String, Value>, String> {
    let mut object = Map::new();
    for field in fields {
        if let Some(value) = field.value()? {
            object.insert(field.field.name.to_string(), value);
        }
    }
    Ok(object)
}

pub(super) struct FieldDraft {
    field: Field,
    before: Option<Value>,
    text: String,
    included: bool,
}

impl FieldDraft {
    fn new(field: Field, current: Option<Value>) -> Self {
        let text = current
            .as_ref()
            .or(field.default.as_ref())
            .map_or_else(String::new, |value| field_text(&field.kind, value));
        let included = current.is_some() || !field.optional;
        Self {
            field,
            before: current,
            text,
            included,
        }
    }

    fn value(&self) -> Result<Option<Value>, String> {
        if !self.included {
            return Ok(None);
        }
        if field_is_text(&self.field.kind) {
            return Ok(Some(Value::String(self.text.clone())));
        }
        parse_field_value(&self.text)
            .map(Some)
            .map_err(|error| format!("{} · {error}", self.field.name))
    }

    pub(super) fn changed(&self) -> bool {
        self.value().ok().is_none_or(|value| value != self.before)
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        ui.push_id(self.field.id, |ui| {
            ui.horizontal(|ui| {
                ui.label(self.field.name.as_ref());
                if self.field.optional {
                    ui.checkbox(&mut self.included, "Set");
                    if !self.included
                        && let Some(default) = &self.field.default
                    {
                        ui.label(format!("Default {default}"));
                    }
                }
            });
            if !self.included {
                return;
            }
            match &self.field.kind {
                FieldKind::Bool => {
                    let mut on = self.text == "true";
                    if ui.checkbox(&mut on, "Enabled").changed() || self.text.is_empty() {
                        self.text = on.to_string();
                    }
                }
                FieldKind::Enum(variants) => {
                    egui::ComboBox::from_id_salt("variants")
                        .selected_text(&self.text)
                        .show_ui(ui, |ui| {
                            for variant in variants {
                                ui.selectable_value(
                                    &mut self.text,
                                    variant.to_string(),
                                    variant.as_ref(),
                                );
                            }
                        });
                }
                FieldKind::Struct(_) | FieldKind::List { .. } => {
                    ui.text_edit_multiline(&mut self.text);
                }
                _ => {
                    ui.text_edit_singleline(&mut self.text);
                }
            }
        });
    }
}

fn field_text(kind: &FieldKind, value: &Value) -> String {
    if field_is_text(kind)
        && let Some(text) = value.as_str()
    {
        return text.to_owned();
    }
    value.to_string()
}

fn field_is_text(kind: &FieldKind) -> bool {
    matches!(
        kind,
        FieldKind::Text | FieldKind::Reference(_) | FieldKind::Enum(_)
    )
}

/// Seed a KDL draft. Reference keys and required list elements are supplied
/// by the author. Publication validates the completed record.
pub(super) fn template(registry: &Registry, schema: &Schema) -> Result<Value, String> {
    let SchemaKind::Record { components, .. } = &schema.kind else {
        return Err("Select a record type, not a component".into());
    };
    let mut object = required_fields(&schema.fields);
    let mut included = Map::new();
    for (id, required) in components {
        if *required {
            let component = registry
                .get(id.as_ref())
                .ok_or_else(|| format!("Unknown component {id}"))?;
            included.insert(
                id.to_string(),
                Value::Object(required_fields(&component.fields)),
            );
        }
    }
    if !included.is_empty() {
        object.insert(COMPONENTS_FIELD.into(), Value::Object(included));
    }
    Ok(Value::Object(object))
}

fn required_fields(fields: &[Field]) -> Map<String, Value> {
    fields
        .iter()
        .filter(|field| !field.optional)
        .map(|field| {
            let value = match &field.kind {
                FieldKind::Bool => Value::Bool(false),
                FieldKind::Text | FieldKind::Reference(_) => Value::String(String::new()),
                FieldKind::U16 { min, .. } => Value::from(*min),
                FieldKind::U32 { min, .. } => Value::from(*min),
                FieldKind::F32 { min, max } => Value::from(0.0f32.clamp(*min, *max)),
                FieldKind::Enum(variants) => Value::String(
                    variants
                        .first()
                        .map_or_else(String::new, ToString::to_string),
                ),
                FieldKind::Struct(fields) => Value::Object(required_fields(fields)),
                FieldKind::List { .. } => Value::Array(Vec::new()),
            };
            (field.name.to_string(), value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_optional_default_and_explicit_value_keep_distinct_presence() {
        let key = Value::String("test.package:0x1".into());
        let field = Field {
            id: 1,
            name: "target".into(),
            kind: FieldKind::Reference("test.target".parse().unwrap()),
            optional: true,
            default: Some(key.clone()),
        };
        let mut draft = FieldDraft::new(field, None);
        assert_eq!(draft.value().unwrap(), None);
        assert!(!draft.changed());
        draft.included = true;
        assert_eq!(draft.value().unwrap(), Some(key));
        assert!(draft.changed());
    }

    #[test]
    fn invalid_number_draft_reports_the_field_without_changing_original_value() {
        let field = Field {
            id: 7,
            name: "damage".into(),
            kind: FieldKind::U16 {
                min: 0,
                max: u16::MAX,
            },
            optional: false,
            default: None,
        };
        let value = Value::from(10);
        let mut draft = FieldDraft::new(field, Some(value.clone()));
        draft.text = "invalid".into();
        assert!(draft.value().unwrap_err().starts_with("damage"));
        assert!(draft.changed());
        assert_eq!(draft.before, Some(value));
    }
}
