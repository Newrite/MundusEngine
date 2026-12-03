use mundus_vfs::ResourceFingerprint;

use crate::{
    COMPONENTS_FIELD,
    resident::{RecordView, ReferenceView, StructView, ValueView},
};

/// Fingerprint the authored presence and typed values, independent of both MREC
/// and resident slots. Keep the existing recipe digest across representation changes.
#[derive(Default)]
pub(super) struct Scratch<'a> {
    objects: Vec<Vec<(&'a str, ValueView<'a>)>>,
}

impl<'a> Scratch<'a> {
    pub(super) fn hash(&mut self, view: RecordView<'a>) -> ResourceFingerprint {
        let mut hash = blake3::Hasher::new_derive_key("mundus.records/resident-value/v1");
        let len = self.object(&mut hash, view.fields(), Some(view));
        ResourceFingerprint {
            len,
            digest: *hash.finalize().as_bytes(),
        }
    }

    fn object(
        &mut self,
        hash: &mut blake3::Hasher,
        object: StructView<'a>,
        record: Option<RecordView<'a>>,
    ) -> u64 {
        let mut fields = self.objects.pop().unwrap_or_default();
        fields.extend(object.entries().map(|(field, value)| (&*field.name, value)));
        fields.sort_unstable_by_key(|(name, _)| *name);
        let components = record
            .map(|record| record.components())
            .filter(|items| items.len() > 0);
        let mut len = sequence(hash, 7, fields.len() + usize::from(components.is_some()));
        let split = fields.partition_point(|(name, _)| *name < COMPONENTS_FIELD);
        for &(name, value) in &fields[..split] {
            len += text(hash, name) + self.value(hash, value);
        }
        if let Some(components) = components {
            len += text(hash, COMPONENTS_FIELD) + sequence(hash, 7, components.len());
            for (descriptor, body) in components {
                len += text(hash, descriptor.id.as_str()) + self.object(hash, body, None);
            }
        }
        for &(name, value) in &fields[split..] {
            len += text(hash, name) + self.value(hash, value);
        }
        fields.clear();
        self.objects.push(fields);
        len
    }

    fn value(&mut self, hash: &mut blake3::Hasher, value: ValueView<'a>) -> u64 {
        match value {
            ValueView::Bool(value) => {
                hash.update(&[1, u8::from(value)]);
                2
            }
            ValueView::U16(value) => number(hash, 2, u64::from(value)),
            ValueView::U32(value) => number(hash, 2, u64::from(value)),
            ValueView::F32(value) => number(hash, 4, f64::from(value).to_bits()),
            ValueView::Text(value) | ValueView::Enum(value) => {
                hash.update(&[5]);
                1 + text(hash, value)
            }
            ValueView::Reference(reference) => reference_text_hash(hash, reference),
            ValueView::Struct(value) => self.object(hash, value, None),
            ValueView::List(values) => {
                let mut len = sequence(hash, 6, values.len());
                for value in values.iter() {
                    len += self.value(hash, value);
                }
                len
            }
        }
    }
}

fn number(hash: &mut blake3::Hasher, tag: u8, bits: u64) -> u64 {
    hash.update(&[tag]);
    hash.update(&bits.to_le_bytes());
    9
}

fn sequence(hash: &mut blake3::Hasher, tag: u8, len: usize) -> u64 {
    number(hash, tag, len as u64)
}

fn text(hash: &mut blake3::Hasher, value: &str) -> u64 {
    let len = value.len() as u64;
    hash.update(&len.to_le_bytes());
    hash.update(value.as_bytes());
    8 + len
}

fn reference_text_hash(hash: &mut blake3::Hasher, reference: ReferenceView<'_>) -> u64 {
    // Hash the stable spelling without assembling a textual RecordKey.
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let origin = reference.origin().as_bytes();
    let local = reference.local().get();
    let mut buffer = [0; 8];
    for (i, byte) in buffer.iter_mut().rev().enumerate() {
        *byte = HEX[((local >> (4 * i)) & 15) as usize];
    }
    let digits = &buffer[local.leading_zeros() as usize / 4..];
    let len = (origin.len() + 3 + digits.len()) as u64;
    hash.update(&[5]);
    hash.update(&len.to_le_bytes());
    hash.update(origin);
    hash.update(b":0x");
    hash.update(digits);
    9 + len
}
