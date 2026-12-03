//! Compact immutable definitions and schema-checked access to one accepted generation.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Weak};

use serde_json::Value;

use crate::schema::count_schema_access;
use crate::{
    COMPONENTS_FIELD, Error, Field, FieldKind, LocalId, PackedKey, RecordKey, RecordType, Schema,
    SchemaId, Snapshot, SymbolId,
};

/// A checked interval in one arena slab. The interval's slab is specified by its descriptor.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Span {
    start: u32,
    count: u32,
}

impl Span {
    fn append(start: usize, count: usize) -> Result<Self, Error> {
        let overflow = || Error::new("resident value slab exceeds its u32 address space");
        start
            .checked_add(count)
            .and_then(|end| u32::try_from(end).ok())
            .ok_or_else(overflow)?;
        Ok(Self {
            start: start as u32,
            count: count as u32,
        })
    }

    fn start(self) -> usize {
        self.start as usize
    }

    fn len(self) -> usize {
        self.count as usize
    }

    fn range(self) -> std::ops::Range<usize> {
        self.start()..self.start() + self.len()
    }
}

/// Value bits. The descriptor supplies the tag, so every cell takes eight bytes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cell(u32, u32);

impl Cell {
    pub(crate) fn bool(value: bool) -> Self {
        Self(u32::from(value), 0)
    }

    pub(crate) fn integer(value: u32) -> Self {
        Self(value, 0)
    }

    pub(crate) fn float(value: f32) -> Self {
        Self(value.to_bits(), 0)
    }

    pub(crate) fn text(slot: u32) -> Self {
        Self(slot, 0)
    }

    pub(crate) fn variant(slot: u32) -> Self {
        Self(slot, 0)
    }

    pub(crate) fn reference(target: PackedKey) -> Self {
        Self(target.package.get(), target.local.get())
    }

    pub(crate) fn structure(span: Span) -> Self {
        Self(span.start, span.count)
    }

    pub(crate) fn list(span: Span) -> Self {
        Self(span.start, span.count)
    }

    fn span(self) -> Span {
        Span {
            start: self.0,
            count: self.1,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Component {
    schema: u32,
    fields: Span,
}

fn text_at<'a>(text: &'a str, ends: &[usize], slot: usize) -> &'a str {
    let start = if slot == 0 { 0 } else { ends[slot - 1] };
    &text[start..ends[slot]]
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Root {
    pub(crate) schema: u32,
    pub(crate) fields: Span,
    pub(crate) components: Span,
}

#[derive(Default)]
pub(crate) struct ArenaBuilder {
    field_slots: Vec<u16>,
    field_values: Vec<Cell>,
    list_values: Vec<Cell>,
    components: Vec<Component>,
    text: String,
    text_ends: Vec<usize>,
    text_hash: RandomState,
    text_heads: HashMap<u64, u32>,
    text_next: Vec<u32>,
}

impl ArenaBuilder {
    pub(crate) fn reserve_fields(&mut self, count: usize) -> Result<Span, Error> {
        let span = Span::append(self.field_slots.len(), count)?;
        let end = span.range().end;
        self.field_slots.resize(end, 0);
        self.field_values.resize(end, Cell::default());
        Ok(span)
    }

    pub(crate) fn set_field(&mut self, span: Span, index: usize, descriptor: u16, value: Cell) {
        debug_assert!(index < span.len());
        let slot = span.start() + index;
        self.field_slots[slot] = descriptor;
        self.field_values[slot] = value;
    }

    pub(crate) fn reserve_list(&mut self, count: usize) -> Result<Span, Error> {
        let span = Span::append(self.list_values.len(), count)?;
        self.list_values.resize(span.range().end, Cell::default());
        Ok(span)
    }

    pub(crate) fn set_list_item(&mut self, span: Span, index: usize, value: Cell) {
        debug_assert!(index < span.len());
        self.list_values[span.start() + index] = value;
    }

    pub(crate) fn reserve_components(&mut self, count: usize) -> Result<Span, Error> {
        let span = Span::append(self.components.len(), count)?;
        self.components
            .resize(span.range().end, Component::default());
        Ok(span)
    }

    pub(crate) fn set_component(&mut self, span: Span, index: usize, schema: u32, fields: Span) {
        debug_assert!(index < span.len());
        self.components[span.start() + index] = Component { schema, fields };
    }

    pub(crate) fn intern_text(&mut self, text: &str) -> Result<u32, Error> {
        let hash = self.text_hash.hash_one(text);
        let head = self.text_heads.get(&hash).copied().unwrap_or(u32::MAX);
        let mut slot = head;
        while slot != u32::MAX {
            let index = slot as usize;
            if text_at(&self.text, &self.text_ends, index) == text {
                return Ok(slot);
            }
            slot = self.text_next[index];
        }
        let slot = u32::try_from(self.text_ends.len())
            .ok()
            .filter(|&value| value != u32::MAX)
            .ok_or_else(|| Error::new("resident text slot overflow"))?;
        self.text.push_str(text);
        self.text_ends.push(self.text.len());
        self.text_next.push(head);
        self.text_heads.insert(hash, slot);
        Ok(slot)
    }

    pub(crate) fn finish(self) -> Arena {
        Arena {
            field_slots: self.field_slots.into_boxed_slice(),
            field_values: self.field_values.into_boxed_slice(),
            list_values: self.list_values.into_boxed_slice(),
            components: self.components.into_boxed_slice(),
            text: self.text.into_boxed_str(),
            text_ends: self.text_ends.into_boxed_slice(),
        }
    }
}

pub(crate) struct Arena {
    field_slots: Box<[u16]>,
    field_values: Box<[Cell]>,
    list_values: Box<[Cell]>,
    components: Box<[Component]>,
    text: Box<str>,
    text_ends: Box<[usize]>,
}

/// Logical sizes of the compact canonical tables. Indexes, descriptors and allocator
/// overhead are accounted for separately.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResidentStats {
    pub field_cells: usize,
    pub list_cells: usize,
    pub component_values: usize,
    pub text_values: usize,
    pub text_bytes: usize,
    pub value_bytes: usize,
}

impl Arena {
    pub(crate) fn stats(&self) -> ResidentStats {
        ResidentStats {
            field_cells: self.field_values.len(),
            list_cells: self.list_values.len(),
            component_values: self.components.len(),
            text_values: self.text_ends.len(),
            text_bytes: self.text.len(),
            value_bytes: size_of_val(self.field_slots.as_ref())
                + size_of_val(self.field_values.as_ref())
                + size_of_val(self.list_values.as_ref())
                + size_of_val(self.components.as_ref())
                + self.text.len()
                + size_of_val(self.text_ends.as_ref()),
        }
    }
}

#[derive(Clone, Copy)]
struct Context<'a> {
    arena: &'a Arc<Arena>,
    snapshot: &'a Snapshot,
}

impl<'a> Context<'a> {
    fn schema(self, slot: u32) -> &'a Schema {
        self.snapshot.schema_at(slot)
    }

    fn structure(self, slot: Span, fields: &'a [Field]) -> StructView<'a> {
        StructView {
            context: self,
            fields,
            present: &self.arena.field_slots[slot.range()],
            values: &self.arena.field_values[slot.range()],
        }
    }

    fn view(self, value: Cell, kind: &'a FieldKind) -> ValueView<'a> {
        match kind {
            FieldKind::Bool => ValueView::Bool(value.0 != 0),
            FieldKind::U16 { .. } => ValueView::U16(value.0 as u16),
            FieldKind::U32 { .. } => ValueView::U32(value.0),
            FieldKind::F32 { .. } => ValueView::F32(f32::from_bits(value.0)),
            FieldKind::Text => ValueView::Text(text_at(
                &self.arena.text,
                &self.arena.text_ends,
                value.0 as usize,
            )),
            FieldKind::Enum(variants) => ValueView::Enum(&variants[value.0 as usize]),
            FieldKind::Reference(target_schema) => ValueView::Reference(ReferenceView {
                snapshot: self.snapshot,
                key: PackedKey {
                    package: SymbolId::new(value.0),
                    local: LocalId::new(value.1).expect("checked nonzero reference key"),
                },
                target_schema,
            }),
            FieldKind::Struct(fields) => ValueView::Struct(self.structure(value.span(), fields)),
            FieldKind::List { item, .. } => ValueView::List(ListView {
                context: self,
                cells: &self.arena.list_values[value.span().range()],
                item,
            }),
        }
    }
}

/// Borrowed record from one live snapshot. Keeping the store alive keeps its views valid.
#[derive(Clone, Copy)]
pub struct RecordView<'a> {
    context: Context<'a>,
    key: PackedKey,
    root: &'a Root,
}

impl<'a> RecordView<'a> {
    pub(crate) fn new(
        arena: &'a Arc<Arena>,
        snapshot: &'a Snapshot,
        key: PackedKey,
        root: &'a Root,
    ) -> Self {
        Self {
            context: Context { arena, snapshot },
            key,
            root,
        }
    }

    pub fn key(self) -> RecordKey {
        self.context
            .snapshot
            .key(self.key)
            .expect("accepted record key")
    }

    pub fn packed_key(self) -> PackedKey {
        self.key
    }

    pub fn schema(self) -> &'a Schema {
        self.context.schema(self.root.schema)
    }

    /// Validate the stable type contract of a consumer projection.
    pub fn require_binding<T: RecordType>(self) -> Result<(), Error> {
        let schema = self.schema();
        if schema.id.as_str() != T::SCHEMA || schema.version != T::VERSION {
            return Err(Error::new(format!(
                "{} has schema {} v{}, expected {} v{}",
                self.key(),
                schema.id,
                schema.version,
                T::SCHEMA,
                T::VERSION
            )));
        }
        schema.check_binding_owner::<T>()
    }

    pub fn fields(self) -> StructView<'a> {
        self.context
            .structure(self.root.fields, &self.schema().fields)
    }

    pub fn component(self, schema_id: &str) -> Option<StructView<'a>> {
        count_schema_access();
        let components = &self.context.arena.components[self.root.components.range()];
        let index = components
            .binary_search_by(|row| self.context.schema(row.schema).id.as_str().cmp(schema_id))
            .ok()?;
        let component = components[index];
        let schema = self.context.schema(component.schema);
        Some(self.context.structure(component.fields, &schema.fields))
    }

    pub fn components(self) -> impl ExactSizeIterator<Item = (&'a Schema, StructView<'a>)> {
        self.context.arena.components[self.root.components.range()]
            .iter()
            .map(move |row| {
                let schema = self.context.schema(row.schema);
                (schema, self.context.structure(row.fields, &schema.fields))
            })
    }

    /// Allocate an editable/exportable value preserving authored presence.
    pub fn to_document(self) -> Value {
        let mut object = self.fields().document_fields();
        let components = self.components();
        if components.len() != 0 {
            object.insert(
                COMPONENTS_FIELD.into(),
                Value::Object(
                    components
                        .map(|(schema, fields)| {
                            (
                                schema.id.to_string(),
                                Value::Object(fields.document_fields()),
                            )
                        })
                        .collect(),
                ),
            );
        }
        Value::Object(object)
    }
}

/// Prepared field lookup bound to its generation and one exact descriptor shape.
#[derive(Clone, Debug)]
pub struct FieldHandle {
    arena: Weak<Arena>,
    shape: usize,
    slot: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldAccessError {
    DifferentSnapshot,
    DifferentStructure,
}

impl std::fmt::Display for FieldAccessError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::DifferentSnapshot => "field handle belongs to a different snapshot",
            Self::DifferentStructure => "field handle belongs to a different descriptor shape",
        })
    }
}

impl std::error::Error for FieldAccessError {}

/// Borrowed fields of a record, inline component or nested struct.
#[derive(Clone, Copy)]
pub struct StructView<'a> {
    context: Context<'a>,
    fields: &'a [Field],
    present: &'a [u16],
    values: &'a [Cell],
}

impl<'a> StructView<'a> {
    pub fn descriptors(self) -> &'a [Field] {
        self.fields
    }

    pub fn field_handle(self, name: &str) -> Option<FieldHandle> {
        let slot = self.slot_by_name(name)?;
        Some(FieldHandle {
            arena: Arc::downgrade(self.context.arena),
            shape: self.shape(),
            slot,
        })
    }

    /// Return the authored value. An omitted optional field is absent even
    /// when the descriptor specifies a default.
    pub fn field(self, handle: &FieldHandle) -> Result<Option<ValueView<'a>>, FieldAccessError> {
        Ok(self.authored(self.check_handle(handle)?))
    }

    pub fn field_with_default(
        self,
        handle: &FieldHandle,
    ) -> Result<Option<ValueView<'a>>, FieldAccessError> {
        Ok(self.effective(self.check_handle(handle)?))
    }

    /// Resolve a descriptor by name and borrow the authored value.
    pub fn get(self, name: &str) -> Option<ValueView<'a>> {
        self.authored(self.slot_by_name(name)?)
    }

    pub fn field_by_id(self, id: u16) -> Option<ValueView<'a>> {
        self.authored(self.slot_by_id(id)?)
    }

    pub fn field_by_id_with_default(self, id: u16) -> Option<ValueView<'a>> {
        self.effective(self.slot_by_id(id)?)
    }

    pub fn entries(self) -> impl ExactSizeIterator<Item = (&'a Field, ValueView<'a>)> {
        self.present
            .iter()
            .zip(self.values)
            .map(move |(&slot, &value)| {
                let field = &self.fields[usize::from(slot)];
                (field, self.context.view(value, &field.kind))
            })
    }

    fn shape(self) -> usize {
        // The generation check runs first. The descriptor lives as long as that
        // generation, so address equality is sufficient without dereferencing it.
        self.fields.as_ptr().addr()
    }

    fn slot_by_name(self, name: &str) -> Option<u16> {
        count_schema_access();
        let slot = self
            .fields
            .iter()
            .position(|field| field.name.as_ref() == name)?;
        Some(slot as u16)
    }

    fn slot_by_id(self, id: u16) -> Option<u16> {
        let slot = self
            .fields
            .binary_search_by_key(&id, |field| field.id)
            .ok()?;
        Some(slot as u16)
    }

    fn check_handle(self, handle: &FieldHandle) -> Result<u16, FieldAccessError> {
        if handle.arena.as_ptr() != Arc::as_ptr(self.context.arena) {
            return Err(FieldAccessError::DifferentSnapshot);
        }
        if self.shape() != handle.shape {
            return Err(FieldAccessError::DifferentStructure);
        }
        Ok(handle.slot)
    }

    fn authored(self, descriptor: u16) -> Option<ValueView<'a>> {
        let slot = if self.present.len() == self.fields.len() {
            usize::from(descriptor)
        } else {
            self.present.binary_search(&descriptor).ok()?
        };
        let field = &self.fields[usize::from(descriptor)];
        Some(self.context.view(self.values[slot], &field.kind))
    }

    fn effective(self, descriptor: u16) -> Option<ValueView<'a>> {
        self.authored(descriptor).or_else(|| {
            let field = &self.fields[usize::from(descriptor)];
            let default = field.default.as_ref()?;
            Some(match field.kind {
                FieldKind::Bool => ValueView::Bool(default.as_bool()?),
                FieldKind::U16 { .. } => ValueView::U16(default.as_u64()? as u16),
                FieldKind::U32 { .. } => ValueView::U32(default.as_u64()? as u32),
                FieldKind::F32 { .. } => ValueView::F32(default.as_f64()? as f32),
                FieldKind::Text => ValueView::Text(default.as_str()?),
                FieldKind::Enum(_) => ValueView::Enum(default.as_str()?),
                FieldKind::Reference(_) | FieldKind::Struct(_) | FieldKind::List { .. } => {
                    return None;
                }
            })
        })
    }

    fn document_fields(self) -> serde_json::Map<String, Value> {
        self.entries()
            .map(|(field, value)| (field.name.to_string(), value.to_document()))
            .collect()
    }
}

/// Borrowed contiguous list. The descriptor supplies the same item type to each cell.
#[derive(Clone, Copy)]
pub struct ListView<'a> {
    context: Context<'a>,
    cells: &'a [Cell],
    item: &'a FieldKind,
}

impl<'a> ListView<'a> {
    pub fn len(self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(self) -> bool {
        self.cells.is_empty()
    }

    pub fn get(self, index: usize) -> Option<ValueView<'a>> {
        let value = self.cells.get(index)?;
        Some(self.context.view(*value, self.item))
    }

    pub fn iter(self) -> impl ExactSizeIterator<Item = ValueView<'a>> {
        self.cells
            .iter()
            .map(move |&value| self.context.view(value, self.item))
    }
}

/// Typed numeric link bound to its snapshot. Turning it into a stable key
/// clones the owning package symbol. Formatting a string is a separate step.
#[derive(Clone, Copy)]
pub struct ReferenceView<'a> {
    snapshot: &'a Snapshot,
    key: PackedKey,
    target_schema: &'a SchemaId,
}

impl<'a> ReferenceView<'a> {
    pub fn packed_key(self) -> PackedKey {
        self.key
    }

    pub fn key(self) -> RecordKey {
        self.snapshot.key(self.key).expect("accepted reference key")
    }

    pub fn origin(self) -> &'a str {
        self.snapshot
            .package(self.key.package)
            .expect("accepted reference package")
            .as_str()
    }

    pub fn local(self) -> LocalId {
        self.key.local
    }

    pub fn target_schema(self) -> &'a SchemaId {
        self.target_schema
    }

    pub(crate) fn belongs_to(self, snapshot: &Snapshot) -> bool {
        self.snapshot.same_generation(snapshot)
    }
}

impl std::fmt::Display for ReferenceView<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}:{}", self.origin(), self.local())
    }
}

#[derive(Clone, Copy)]
pub enum ValueView<'a> {
    Bool(bool),
    U16(u16),
    U32(u32),
    F32(f32),
    Text(&'a str),
    Enum(&'a str),
    Reference(ReferenceView<'a>),
    Struct(StructView<'a>),
    List(ListView<'a>),
}

impl<'a> ValueView<'a> {
    pub fn as_bool(self) -> Option<bool> {
        if let Self::Bool(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_u16(self) -> Option<u16> {
        if let Self::U16(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_u32(self) -> Option<u32> {
        if let Self::U32(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_f32(self) -> Option<f32> {
        if let Self::F32(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_str(self) -> Option<&'a str> {
        match self {
            Self::Text(value) | Self::Enum(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_reference(self) -> Option<ReferenceView<'a>> {
        if let Self::Reference(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_struct(self) -> Option<StructView<'a>> {
        if let Self::Struct(value) = self {
            Some(value)
        } else {
            None
        }
    }

    pub fn as_list(self) -> Option<ListView<'a>> {
        if let Self::List(value) = self {
            Some(value)
        } else {
            None
        }
    }

    /// Allocate an owned value for authoring, export or an explicit application conversion.
    pub fn to_document(self) -> Value {
        match self {
            Self::Bool(value) => Value::Bool(value),
            Self::U16(value) => Value::from(value),
            Self::U32(value) => Value::from(value),
            Self::F32(value) => Value::from(f64::from(value)),
            Self::Text(value) | Self::Enum(value) => Value::String(value.to_owned()),
            Self::Reference(reference) => {
                let origin = reference.origin();
                let local = reference.local();
                let digits = 8 - local.get().leading_zeros() as usize / 4;
                let mut text = String::with_capacity(origin.len() + 3 + digits);
                write!(text, "{origin}:{local}").expect("writing to a String does not fail");
                Value::String(text)
            }
            Self::Struct(value) => Value::Object(value.document_fields()),
            Self::List(value) => Value::Array(value.iter().map(Self::to_document).collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_end_offsets_preserve_empty_values_and_utf8_boundaries() -> Result<(), Error> {
        let mut builder = ArenaBuilder::default();
        let head = builder.intern_text("α")?;
        let empty = builder.intern_text("")?;
        let tail = builder.intern_text("βγ")?;
        assert_eq!(builder.intern_text("α")?, head);
        assert_eq!(builder.intern_text("")?, empty);
        let arena = builder.finish();
        assert_eq!(arena.text_ends.as_ref(), [2, 2, 6]);
        for (slot, expected) in [(head, "α"), (empty, ""), (tail, "βγ")] {
            assert_eq!(
                text_at(&arena.text, &arena.text_ends, slot as usize),
                expected
            );
        }
        Ok(())
    }
}
