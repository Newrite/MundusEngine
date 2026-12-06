use bevy_egui::egui;
use mundus_records::{
    COMPONENTS_FIELD, DeclaredReference, Field, FieldKind, Operation, PackageId, RecordKey,
    Registry, Schema, SchemaId, SchemaKind,
    storage::{OperationDocument, RecordStore, RecordVersion, parse_field_value},
};
use serde_json::{Map, Value};

pub(super) struct RecordDetail {
    pub(super) versions: Vec<RecordVersion>,
    pub(super) display_name: Option<String>,
    source: Option<usize>,
    pub(super) draft: DraftFields,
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
        let display_name = versions
            .iter()
            .rev()
            .find(|version| version.operation.op == Operation::Put)
            .and_then(|version| {
                version
                    .operation
                    .value
                    .as_ref()
                    .and_then(|value| value.get("name")?.as_str())
                    .or(version.operation.editor_id.as_deref())
            })
            .map(str::to_owned);
        let mut detail = Self {
            versions,
            display_name,
            source,
            draft: DraftFields::default(),
            references: Vec::new(),
        };
        let Some(version) = source.map(|source| &detail.versions[source]) else {
            return Ok(detail);
        };
        let operation = &version.operation;
        if operation.value.is_none() {
            return Ok(detail);
        }
        detail.draft = DraftFields::new(operation, store.registry())?;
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
        self.draft.changed()
    }

    pub(super) fn draft_value(&self) -> Result<Value, String> {
        self.draft.value()
    }

    pub(super) fn draft_operation(&self) -> Result<OperationDocument, String> {
        self.draft
            .operation(&self.source().ok_or("Record missing")?.operation)
    }

    pub(super) fn set_field(&mut self, name: &str, value: &Value) -> Result<(), String> {
        self.draft
            .field_mut(&FieldPath {
                component: None,
                field: name.into(),
            })?
            .set(Some(value))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(in crate::editor) struct FieldPath {
    pub(in crate::editor) component: Option<SchemaId>,
    pub(in crate::editor) field: String,
}

impl FieldPath {
    pub(super) fn label(&self) -> String {
        self.component.as_ref().map_or_else(
            || self.field.clone(),
            |component| format!("{component} / {}", self.field),
        )
    }

    fn body<'a>(&self, body: &'a Value) -> Option<&'a Value> {
        match &self.component {
            Some(component) => body.get(COMPONENTS_FIELD)?.get(component.as_str()),
            None => Some(body),
        }
    }

    pub(super) fn authored_value<'a>(&self, source: &'a OperationDocument) -> Option<&'a Value> {
        self.body(source.value.as_ref()?)?.get(&self.field)
    }

    pub(super) fn copy(
        &self,
        source: &OperationDocument,
        target: &mut OperationDocument,
    ) -> Result<(), String> {
        if source.schema != target.schema || source.version != target.version {
            return Err(format!(
                "Field {} has an incompatible destination schema",
                self.field
            ));
        }
        let source = source.value.as_ref().ok_or("Remove has no fields")?;
        let source = self.body(source).ok_or("The source omits this component")?;
        let value = source.get(&self.field).cloned();
        let body = target.value.as_mut().ok_or("Remove has no fields")?;
        let body = match &self.component {
            Some(component) => body
                .get_mut(COMPONENTS_FIELD)
                .and_then(|values| values.get_mut(component.as_str()))
                .ok_or(
                    "The destination omits this component. Copy the full version to include it.",
                )?,
            None => body,
        };
        let fields = body.as_object_mut().ok_or("Record has no field object")?;
        if let Some(value) = value {
            fields.insert(self.field.clone(), value);
        } else {
            fields.remove(&self.field);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct DraftFields {
    pub(super) fields: Option<Vec<FieldDraft>>,
    pub(super) components: Vec<ComponentDraft>,
}

impl DraftFields {
    pub(super) fn new(operation: &OperationDocument, registry: &Registry) -> Result<Self, String> {
        let Some(body) = &operation.value else {
            return Ok(Self::default());
        };
        let (_, schema) = registry
            .require(operation.schema.as_str(), operation.version)
            .map_err(|error| error.to_string())?;
        let mut detail = Self {
            fields: Some(drafts(&schema.fields, body)),
            components: Vec::new(),
        };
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
        Ok(detail)
    }

    pub(super) fn field_mut(&mut self, path: &FieldPath) -> Result<&mut FieldDraft, String> {
        let fields = match &path.component {
            Some(component) => self
                .components
                .iter_mut()
                .find(|draft| &draft.id == component)
                .map(|component| &mut component.fields),
            None => self.fields.as_mut(),
        };
        fields
            .and_then(|fields| {
                fields
                    .iter_mut()
                    .find(|field| field.field.name.as_ref() == path.field)
            })
            .ok_or_else(|| format!("Record has no field {}", path.field))
    }

    pub(super) fn changed(&self) -> bool {
        self.fields
            .as_ref()
            .is_some_and(|fields| fields.iter().any(FieldDraft::changed))
            || self.components.iter().any(ComponentDraft::changed)
    }

    fn value(&self) -> Result<Value, String> {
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

    pub(super) fn operation(
        &self,
        starting: &OperationDocument,
    ) -> Result<OperationDocument, String> {
        let mut operation = starting.clone();
        if operation.op == Operation::Put && self.changed() {
            operation.value = Some(self.value()?);
        }
        Ok(operation)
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

pub(in crate::editor) struct FieldDraft {
    field: Field,
    before: Option<Value>,
    initial_text: String,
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
            initial_text: text.clone(),
            text,
            included,
        }
    }

    fn value(&self) -> Result<Option<Value>, String> {
        if !self.changed() {
            return Ok(self.before.clone());
        }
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
        let included = self.before.is_some() || !self.field.optional;
        self.included != included || (self.included && self.text != self.initial_text)
    }

    pub(in crate::editor) fn set(&mut self, value: Option<&Value>) -> Result<(), String> {
        if value.is_none() && !self.field.optional {
            return Err(format!("{} is required", self.field.name));
        }
        self.included = value.is_some();
        if let Some(value) = value {
            self.text = field_text(&self.field.kind, value);
        }
        Ok(())
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        ui.push_id(self.field.id, |ui| {
            ui.horizontal(|ui| {
                ui.label(self.field.name.as_ref());
                self.show_presence(ui);
            });
            let _ = self.show_value(ui, true);
        });
    }

    pub(super) fn show_cell(&mut self, ui: &mut egui::Ui) -> Option<egui::Response> {
        ui.push_id(self.field.id, |ui| {
            ui.horizontal(|ui| {
                self.show_presence(ui);
                self.show_value(ui, false)
            })
            .inner
        })
        .inner
    }

    fn show_presence(&mut self, ui: &mut egui::Ui) {
        if self.field.optional {
            ui.checkbox(&mut self.included, "Set");
            if !self.included
                && let Some(default) = &self.field.default
            {
                ui.label(format!("Default {default}"));
            }
        }
    }

    fn show_value(&mut self, ui: &mut egui::Ui, multiline: bool) -> Option<egui::Response> {
        if !self.included {
            return None;
        }
        match &self.field.kind {
            FieldKind::Bool => {
                let mut on = self.text == "true";
                if ui.checkbox(&mut on, "Enabled").changed() || self.text.is_empty() {
                    self.text = on.to_string();
                }
                None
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
                None
            }
            FieldKind::Struct(_) | FieldKind::List { .. } if multiline => {
                Some(ui.text_edit_multiline(&mut self.text))
            }
            _ => Some(ui.text_edit_singleline(&mut self.text)),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct FieldInput {
    pub(super) path: FieldPath,
    pub(super) text: String,
    pub(super) included: bool,
}

impl DraftFields {
    pub(super) fn inputs(&self) -> Vec<FieldInput> {
        let inputs = |component: Option<&SchemaId>, fields: &[FieldDraft]| {
            fields
                .iter()
                .filter(|field| field.changed())
                .map(|field| FieldInput {
                    path: FieldPath {
                        component: component.cloned(),
                        field: field.field.name.to_string(),
                    },
                    text: field.text.clone(),
                    included: field.included,
                })
                .collect::<Vec<_>>()
        };
        let mut result = self
            .fields
            .as_deref()
            .map_or_else(Vec::new, |fields| inputs(None, fields));
        for component in &self.components {
            result.extend(inputs(Some(&component.id), &component.fields));
        }
        result
    }

    pub(super) fn restore_inputs(&mut self, inputs: &[FieldInput]) -> Result<(), String> {
        for input in inputs {
            let field = self.field_mut(&input.path)?;
            field.text.clone_from(&input.text);
            field.included = input.included;
        }
        Ok(())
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
    use serde_json::json;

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

    #[test]
    fn rebasing_only_changed_inputs_retains_invalid_text() {
        let field = |id, name: &'static str| Field {
            id,
            name: name.into(),
            kind: FieldKind::U16 {
                min: 0,
                max: u16::MAX,
            },
            optional: false,
            default: None,
        };
        let damage = field(1, "damage");
        let mass = field(2, "mass");
        let mut pending = DraftFields {
            fields: Some(vec![
                FieldDraft::new(damage.clone(), Some(json!(81))),
                FieldDraft::new(mass.clone(), Some(json!(920))),
            ]),
            ..Default::default()
        };
        let mass_path = FieldPath {
            component: None,
            field: "mass".into(),
        };
        pending.field_mut(&mass_path).unwrap().text = "invalid".into();
        let mut latest = DraftFields {
            fields: Some(vec![
                FieldDraft::new(damage, Some(json!(79))),
                FieldDraft::new(mass, Some(json!(920))),
            ]),
            ..Default::default()
        };
        latest.restore_inputs(&pending.inputs()).unwrap();
        let damage_path = FieldPath {
            component: None,
            field: "damage".into(),
        };
        assert_eq!(
            latest.field_mut(&damage_path).unwrap().value().unwrap(),
            Some(json!(79))
        );
        let mass = latest.field_mut(&mass_path).unwrap();
        assert_eq!(mass.text, "invalid");
        assert!(mass.value().is_err());
    }

    fn operation(body: Value) -> OperationDocument {
        OperationDocument {
            key: "test.base:0x1".parse().unwrap(),
            schema: "test.record".parse().unwrap(),
            version: 1,
            editor_id: None,
            op: Operation::Put,
            value: Some(body),
        }
    }

    #[test]
    fn copying_an_optional_field_preserves_presence_and_the_rest_of_the_destination() {
        let absent = operation(json!({"amount": 1}));
        let explicit = operation(json!({"amount": 2, "enabled": true}));
        let body = json!({"amount": 3, "$components": {"test.extra": {"other": 4}}});
        let mut destination = operation(body.clone());
        let field = FieldPath {
            component: None,
            field: "enabled".into(),
        };
        field.copy(&explicit, &mut destination).unwrap();
        assert_eq!(destination.value.as_ref().unwrap()["enabled"], true);
        field.copy(&absent, &mut destination).unwrap();
        assert_eq!(destination.value, Some(body));
    }
}
