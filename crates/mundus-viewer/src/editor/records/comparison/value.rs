use bevy_egui::egui;
use mundus_records::{Field, FieldKind, Lookup, PackageId, RecordKey, storage::RecordStore};
use serde_json::Value;

use super::Cell;
use crate::editor::records::catalog::record_name;

impl<'a> Cell<'a> {
    fn value(self, field: Option<&'a Field>) -> Option<&'a Value> {
        match self {
            Self::Omitted => field.and_then(|field| field.default.as_ref()),
            Self::Value(value) => Some(value),
            _ => None,
        }
    }

    pub(super) fn has_value(self, field: Option<&Field>) -> bool {
        matches!(self, Self::EditorId(_)) || self.value(field).is_some()
    }

    pub(super) fn exact(self, field: Option<&Field>) -> Option<String> {
        if let Self::EditorId(id) = self {
            Some(id.to_owned())
        } else {
            self.value(field).map(Value::to_string)
        }
    }

    fn presence(self, field: Option<&Field>) -> Option<&'static str> {
        match self {
            Self::NoOperation => Some("No operation"),
            Self::Removed => Some("Remove"),
            Self::OmittedComponent => Some("Component omitted"),
            Self::Component => Some("Present"),
            Self::Omitted => Some(if self.value(field).is_some() {
                "Omitted / default"
            } else {
                "Omitted"
            }),
            Self::Value(value) if field.and_then(|field| field.default.as_ref()) == Some(value) => {
                Some("Authored default")
            }
            Self::Value(_) | Self::EditorId(_) => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Preview {
    pub(super) text: String,
    pub(super) numeric: bool,
    pub(super) muted: bool,
    pub(super) expand: bool,
    pub(super) swatch: Option<egui::Color32>,
    pub(super) link: Option<RecordKey>,
}

impl Preview {
    pub(super) fn new(
        cell: Cell<'_>,
        field: Option<&Field>,
        schema: Option<&str>,
        store: &RecordStore,
    ) -> Self {
        let presence = cell.presence(field);
        let mut preview = match (cell, cell.value(field)) {
            (Cell::EditorId(id), _) => Self {
                text: id.to_owned(),
                ..Self::default()
            },
            (_, Some(value)) => Self::authored(
                value,
                field.map(|field| &field.kind),
                field.and_then(unit),
                material_color(schema, field),
                store,
            ),
            _ => Self {
                muted: true,
                ..Self::default()
            },
        };
        if let Some(presence) = presence {
            preview.text = if preview.text.is_empty() {
                presence.to_owned()
            } else {
                format!("{presence} {}", preview.text)
            };
        }
        preview
    }

    fn authored(
        value: &Value,
        kind: Option<&FieldKind>,
        unit: Option<&str>,
        rgb: bool,
        store: &RecordStore,
    ) -> Self {
        let mut preview = Self::default();
        preview.text = match (kind, value) {
            (Some(FieldKind::Reference(_)), Value::String(value)) => {
                let (name, link) = reference(value, store);
                preview.link = link;
                name
            }
            (_, Value::Array(values)) => {
                preview.expand = true;
                if rgb
                    && let [r, g, b] = values.as_slice()
                    && let (Some(r), Some(g), Some(b)) = (r.as_f64(), g.as_f64(), b.as_f64())
                {
                    // Material tint is authored in sRGB.
                    let channel = |value: f64| (value * 255.).round() as u8;
                    preview.swatch =
                        Some(egui::Color32::from_rgb(channel(r), channel(g), channel(b)));
                    preview.numeric = true;
                    format!("{}  {}  {}", compact(r), compact(g), compact(b))
                } else {
                    format!("{} items", values.len())
                }
            }
            (_, Value::Object(object)) => {
                preview.expand = true;
                format!("{} fields", object.len())
            }
            (Some(FieldKind::F32 { .. }), Value::Number(number)) => {
                preview.numeric = true;
                compact(number.as_f64().unwrap_or_default())
            }
            (_, Value::Number(number)) => {
                preview.numeric = true;
                number.to_string()
            }
            (_, Value::String(text)) => text.to_owned(),
            (_, other) => other.to_string(),
        };
        if preview.numeric
            && let Some(unit) = unit
        {
            preview.text.push(' ');
            preview.text.push_str(unit);
        }
        preview
    }
}

pub(super) enum Accessory {
    Inspect,
    Follow,
}

pub(super) fn accessory(ui: &mut egui::Ui, icon: Accessory) -> egui::Response {
    let (label, strokes): (&str, &[&[[f32; 2]]]) = match icon {
        Accessory::Inspect => ("Inspect value", &[&[[-2., -4.], [2., 0.], [-2., 4.]]]),
        Accessory::Follow => (
            "Open reference",
            &[&[[-3., 3.], [3., -3.]], &[[-2., -3.], [3., -3.], [3., 2.]]],
        ),
    };
    let response = ui.add(egui::Button::new("").small().min_size(egui::vec2(17., 15.)));
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let center = response.rect.center();
    let stroke = ui.style().interact(&response).fg_stroke;
    for points in strokes {
        ui.painter().add(egui::Shape::line(
            points
                .iter()
                .map(|pos| center + egui::vec2(pos[0], pos[1]))
                .collect(),
            stroke,
        ));
    }
    response
}

fn compact(number: f64) -> String {
    if number != 0. && !(0.001..1_000_000.).contains(&number.abs()) {
        return format!("{number:.2e}");
    }
    let display = format!("{number:.3}");
    display
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn material_color(schema: Option<&str>, field: Option<&Field>) -> bool {
    schema == Some("mundus.native.material")
        && field.is_some_and(|field| field.name.as_ref() == "color")
}

// Schema field names explicitly carrying a unit can supply it without changing
// package schema contracts. Unqualified plugin fields retain their own scale.
fn unit(field: &Field) -> Option<&'static str> {
    ["Meters", "Grams"]
        .into_iter()
        .zip(["m", "g"])
        .find_map(|(suffix, unit)| field.name.ends_with(suffix).then_some(unit))
}

fn reference(address: &str, store: &RecordStore) -> (String, Option<RecordKey>) {
    let Ok(key) = address.parse::<RecordKey>() else {
        return (address.to_owned(), None);
    };
    match store.snapshot().outcome(&key) {
        Lookup::Found(winner) => {
            let name = store
                .view_winner(winner)
                .ok()
                .and_then(|view| record_name(winner.schema.as_str(), view.fields()))
                .or(winner.editor_id.as_deref())
                .unwrap_or(address);
            (name.to_owned(), Some(key))
        }
        Lookup::Removed(_) => (format!("{address} / target removed"), Some(key)),
        Lookup::Missing => (format!("{address} / target missing"), None),
    }
}

#[derive(Default)]
pub(super) struct Inspector {
    path: Vec<usize>,
}

#[derive(Clone, Copy)]
struct ValueNode<'a> {
    value: Option<&'a Value>,
    kind: Option<&'a FieldKind>,
    unit: Option<&'a str>,
    channels: bool,
    default: bool,
}

impl<'a> ValueNode<'a> {
    fn child_count(self) -> usize {
        match (self.kind, self.value) {
            (Some(FieldKind::Struct(fields)), Some(Value::Object(_))) => fields.len(),
            (_, Some(Value::Array(items))) => items.len(),
            _ => 0,
        }
    }

    fn child(self, index: usize) -> Option<(String, Self)> {
        match (self.kind, self.value?) {
            (Some(FieldKind::Struct(fields)), Value::Object(object)) => {
                let field = fields.get(index)?;
                let authored = object.get(field.name.as_ref());
                Some((
                    field.name.to_string(),
                    Self {
                        value: authored.or(field.default.as_ref()),
                        kind: Some(&field.kind),
                        unit: unit(field),
                        channels: false,
                        default: authored.is_none() && field.default.is_some(),
                    },
                ))
            }
            (Some(FieldKind::List { item, .. }), Value::Array(items)) => {
                let label = if self.channels {
                    ["Red", "Green", "Blue"].get(index).map(ToString::to_string)
                } else {
                    None
                };
                Some((
                    label.unwrap_or_else(|| format!("[{index}]")),
                    Self {
                        value: Some(items.get(index)?),
                        kind: Some(item),
                        unit: self.unit,
                        channels: false,
                        default: false,
                    },
                ))
            }
            _ => None,
        }
    }
}

impl Inspector {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        label: &str,
        provider: &PackageId,
        cell: Cell<'_>,
        field: Option<&Field>,
        schema: Option<&str>,
        store: &RecordStore,
    ) -> (bool, Option<RecordKey>) {
        let mut node = ValueNode {
            value: cell.value(field),
            kind: field.map(|field| &field.kind),
            unit: field.and_then(unit),
            channels: material_color(schema, field),
            default: matches!(cell, Cell::Omitted),
        };
        let mut breadcrumbs = vec![label.to_owned()];
        for &index in &self.path {
            let Some((label, child)) = node.child(index) else {
                break;
            };
            breadcrumbs.push(label);
            node = child;
        }
        self.path.truncate(breadcrumbs.len() - 1);
        let mut open = true;
        let mut follow = None;
        egui::Window::new("Inspect value")
            .id(egui::Id::new("inspect record value"))
            .open(&mut open)
            .collapsible(false)
            .default_width(430.)
            .max_width((ctx.content_rect().width() - 30.).clamp(210., 580.))
            .show(ctx, |ui| {
                ui.label(provider.as_str());
                ui.horizontal_wrapped(|ui| {
                    let last = breadcrumbs.len() - 1;
                    for (i, title) in breadcrumbs.iter().enumerate() {
                        if i > 0 {
                            ui.weak("/");
                        }
                        if i == last {
                            ui.strong(title);
                        } else if ui.link(title).clicked() {
                            self.path.truncate(i);
                            ctx.request_repaint();
                        }
                    }
                });
                if breadcrumbs.len() == 1
                    && let Some(presence) = cell.presence(field)
                {
                    ui.weak(presence);
                }
                ui.horizontal(|ui| {
                    if ui
                        .button(if node.default {
                            "Copy exact default"
                        } else {
                            "Copy exact value"
                        })
                        .clicked()
                    {
                        let exact = if breadcrumbs.len() == 1 {
                            cell.exact(field)
                        } else {
                            node.value.map(Value::to_string)
                        };
                        if let Some(exact) = exact {
                            ctx.copy_text(exact);
                        }
                    }
                    if let Some(Value::String(address)) = node.value
                        && matches!(node.kind, Some(FieldKind::Reference(_)))
                    {
                        let (name, target) = reference(address, store);
                        if let Some(target) = target
                            && ui.link(name).clicked()
                        {
                            follow = Some(target);
                        }
                    }
                });
                let count = node.child_count();
                if count == 0 {
                    egui::ScrollArea::vertical()
                        .max_height(240.)
                        .show(ui, |ui| {
                            if let Some(exact) = node
                                .value
                                .map(Value::to_string)
                                .or_else(|| cell.exact(field))
                            {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(exact).monospace())
                                        .wrap()
                                        .selectable(true),
                                );
                            }
                        });
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt(("value components", &breadcrumbs))
                    .max_height(250.)
                    .show_rows(ui, 22., count, |ui, rows| {
                        for i in rows {
                            let Some((label, child)) = node.child(i) else {
                                continue;
                            };
                            ui.horizontal(|ui| {
                                let key_width = (ui.available_width() * 0.4).clamp(95., 185.);
                                ui.add_sized([key_width, 22.], egui::Label::new(&label).truncate());
                                if let Some(value) = child.value {
                                    let preview = Preview::authored(
                                        value, child.kind, child.unit, false, store,
                                    );
                                    let can_follow = preview.link.is_some();
                                    let width = (ui.available_width()
                                        - if can_follow { 45. } else { 23. })
                                    .max(15.);
                                    let label = if child.child_count() == 0 && !can_follow {
                                        match child.unit {
                                            Some(unit) => format!("{value} {unit}"),
                                            None => value.to_string(),
                                        }
                                    } else {
                                        preview.text
                                    };
                                    let label = if child.default {
                                        format!("Default {label}")
                                    } else {
                                        label
                                    };
                                    ui.add_sized([width, 22.], egui::Label::new(&label).truncate())
                                        .on_hover_text(&label);
                                    if accessory(ui, Accessory::Inspect)
                                        .on_hover_text("Inspect component")
                                        .clicked()
                                    {
                                        self.path.push(i);
                                    }
                                    if let Some(target) = preview.link
                                        && accessory(ui, Accessory::Follow)
                                            .on_hover_text(format!("Open {target}"))
                                            .clicked()
                                    {
                                        follow = Some(target);
                                    }
                                } else {
                                    ui.weak("Omitted");
                                }
                            });
                        }
                    });
            });
        (open, follow)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn exact_values_and_omissions_survive_compact_preview() {
        let field = Field {
            id: 1,
            name: "heightMeters".into(),
            kind: FieldKind::F32 { min: 0., max: 1. },
            optional: true,
            default: Some(json!(0.7400000095367432)),
        };
        let exact = field.default.as_ref().unwrap();
        assert_eq!(compact(exact.as_f64().unwrap()), "0.74");
        assert_eq!(unit(&field), Some("m"));
        assert_eq!(
            Cell::Value(exact).exact(Some(&field)),
            Some(exact.to_string())
        );
        assert_eq!(
            Cell::Omitted.presence(Some(&field)),
            Some("Omitted / default")
        );
        assert_eq!(
            Cell::Value(exact).presence(Some(&field)),
            Some("Authored default")
        );
        assert_eq!(Cell::NoOperation.exact(Some(&field)), None);
        assert_eq!(Cell::Removed.exact(Some(&field)), None);
        assert_ne!(compact(0.000000012345), "0");
    }
}
