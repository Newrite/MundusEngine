use bevy_egui::egui;
use mundus_records::{
    COMPONENTS_FIELD, DeclaredReference, Field, FieldKind, Lookup, Operation, RecordKey, Registry,
    Schema, SchemaId, SchemaKind,
    storage::{OperationDocument, RecordStore, parse_field_value},
};
use serde_json::{Map, Value};

pub(super) struct Contributor {
    pub(super) package: String,
    pub(super) release: Option<u32>,
    pub(super) source: String,
    pub(super) operation: Operation,
}

pub(super) struct RecordDetail {
    pub(super) contributors: Vec<Contributor>,
    pub(super) op: Option<Operation>,
    pub(super) schema: Option<SchemaId>,
    pub(super) version: u32,
    pub(super) editor_id: Option<String>,
    pub(super) fields: Option<Vec<FieldDraft>>,
    pub(super) components: Vec<ComponentDraft>,
    pub(super) references: Vec<DeclaredReference>,
}

impl RecordDetail {
    pub(super) fn open(store: &RecordStore, key: &RecordKey) -> Result<Self, String> {
        let snapshot = store.snapshot();
        let registry = store.registry();
        let mut detail = Self {
            contributors: Vec::new(),
            op: None,
            schema: None,
            version: 0,
            editor_id: None,
            fields: None,
            components: Vec::new(),
            references: Vec::new(),
        };
        let winner = match snapshot.outcome(key) {
            Lookup::Found(winner) | Lookup::Removed(winner) => winner,
            Lookup::Missing => return Ok(detail),
        };
        if let Some(chain) = snapshot.chain(winner.key) {
            detail.contributors.extend(chain.iter().map(|candidate| {
                Contributor {
                    package: snapshot
                        .package(candidate.provider)
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    release: snapshot.package_release(candidate.provider),
                    source: candidate.source.to_string(),
                    operation: candidate.op,
                }
            }));
        }
        detail.op = Some(winner.op);
        detail.schema = Some(winner.schema.clone());
        detail.version = winner.version;
        detail.editor_id = winner.editor_id.clone();
        if winner.op == Operation::Put {
            let (_, schema) = registry
                .require(winner.schema.as_ref(), winner.version)
                .map_err(|error| error.to_string())?;
            let body = store.body(winner).map_err(|error| error.to_string())?;
            detail.fields = Some(drafts(schema, body));
            if let Some(components) = body.get(COMPONENTS_FIELD).and_then(Value::as_object) {
                for (id, value) in components {
                    let schema = registry
                        .get(id)
                        .ok_or_else(|| format!("Unknown component {id}"))?;
                    detail.components.push(ComponentDraft {
                        id: schema.id.clone(),
                        version: schema.version,
                        fields: drafts(schema, value),
                    });
                }
            }
            detail.references = registry
                .references(winner.schema.as_ref(), winner.version, body)
                .map_err(|error| error.to_string())?;
        }
        Ok(detail)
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

    pub(super) fn draft_operation(&self, key: RecordKey) -> Result<OperationDocument, String> {
        let op = self.op.ok_or("Record missing")?;
        let value = if op == Operation::Put {
            Some(self.draft_value()?)
        } else {
            None
        };
        Ok(OperationDocument {
            key,
            schema: self.schema.clone().ok_or("Record has no schema")?,
            version: self.version,
            editor_id: self.editor_id.clone(),
            op,
            value,
        })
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

fn drafts(schema: &Schema, value: &Value) -> Vec<FieldDraft> {
    schema
        .fields
        .iter()
        .map(|field| FieldDraft::new(field.clone(), value.get(field.name.as_ref())))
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
    fn new(field: Field, current: Option<&Value>) -> Self {
        let text = match current.or(field.default.as_ref()) {
            Some(Value::String(value)) if field_is_text(&field.kind) => value.clone(),
            Some(value) => value.to_string(),
            None => String::new(),
        };
        let included = current.is_some() || !field.optional;
        Self {
            field,
            before: current.cloned(),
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
        let mut draft = FieldDraft::new(field, Some(&value));
        draft.text = "invalid".into();
        assert!(draft.value().unwrap_err().starts_with("damage"));
        assert!(draft.changed());
        assert_eq!(draft.before, Some(value));
    }
}
