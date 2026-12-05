use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use crate::Error;

pub(super) const MAGIC: &[u8; 8] = b"MUNDREC\0";
pub(super) const VERSION: u32 = 1;
pub(super) const HEADER_BYTES: usize = 48;
const ENTRY_BYTES: usize = 24;
pub(super) const SECTIONS: usize = 5;
pub(super) const PAYLOAD_START: usize = HEADER_BYTES + ENTRY_BYTES * SECTIONS;
pub(super) const MISSING: u32 = u32::MAX;
pub(super) const MAX_DEPTH: usize = 64;

pub(super) fn err(message: impl std::fmt::Display) -> Error {
    Error::new(format!("MREC: {message}"))
}

pub(super) fn small(n: usize) -> Result<u32, Error> {
    let n = u32::try_from(n).map_err(|_| err("table or collection exceeds u32"))?;
    if n == MISSING {
        return Err(err("table or collection exceeds the MREC limit"));
    }
    Ok(n)
}

fn align(value: usize) -> Result<usize, Error> {
    value
        .checked_next_multiple_of(8)
        .ok_or_else(|| err("section alignment overflow"))
}

pub(super) fn assemble(sections: [Writer; SECTIONS]) -> Result<Vec<u8>, Error> {
    let len = sections.iter().try_fold(PAYLOAD_START, |end, section| {
        align(end)?
            .checked_add(section.len())
            .ok_or_else(|| err("file length overflow"))
    })?;
    let mut file = Vec::with_capacity(len);
    file.resize(PAYLOAD_START, 0);
    file[..8].copy_from_slice(MAGIC);
    file[8..12].copy_from_slice(&VERSION.to_le_bytes());
    file[12..16].copy_from_slice(&(SECTIONS as u32).to_le_bytes());
    for (index, section) in sections.into_iter().enumerate() {
        let offset = align(file.len())?;
        let mut entry = Writer::default();
        entry.u32(index as u32 + 1);
        entry.u32(0);
        entry.u64(offset as u64);
        entry.u64(section.len() as u64);
        let directory = HEADER_BYTES + index * ENTRY_BYTES;
        file[directory..directory + ENTRY_BYTES].copy_from_slice(&entry.0);
        file.resize(offset, 0);
        file.extend(section.0);
    }
    let fingerprint = blake3::hash(&file[HEADER_BYTES..]);
    file[16..HEADER_BYTES].copy_from_slice(fingerprint.as_bytes());
    Ok(file)
}

pub(super) struct CheckedSections<'a> {
    pub contents: [&'a [u8]; SECTIONS],
    pub digest: [u8; 32],
}

pub(super) struct Directory {
    pub ranges: [Range<usize>; SECTIONS],
    digest: [u8; 32],
}

pub(super) fn directory(bytes: &[u8], file_len: usize) -> Result<Directory, Error> {
    let mut header = Reader::new(bytes);
    if header.take(8)? != MAGIC {
        return Err(err("invalid package magic"));
    }
    let version = header.u32()?;
    if version != VERSION {
        return Err(err(format!(
            "unsupported version {version}, expected {VERSION}"
        )));
    }
    if header.u32()? != SECTIONS as u32 {
        return Err(err("invalid directory count"));
    }
    let digest = header.array()?;
    let mut ranges = std::array::from_fn(|_| 0..0);
    let mut previous_end = PAYLOAD_START;
    for (index, range) in ranges.iter_mut().enumerate() {
        if header.u32()? != index as u32 + 1 || header.u32()? != 0 {
            return Err(err("invalid section kind or reserved field"));
        }
        let offset = header.u64()?;
        let len = header.u64()?;
        let end = offset
            .checked_add(len)
            .and_then(|end| usize::try_from(end).ok())
            .filter(|&end| end <= file_len)
            .ok_or_else(|| err("file range lies outside its section"))?;
        let expected = align(previous_end)?;
        if offset != expected as u64 {
            return Err(err("invalid section alignment or order"));
        }
        *range = expected..end;
        previous_end = end;
    }
    if previous_end != file_len {
        return Err(err("invalid package extent"));
    }
    Ok(Directory { ranges, digest })
}

pub(super) fn sections(bytes: &[u8]) -> Result<CheckedSections<'_>, Error> {
    let Directory { ranges, digest } = directory(bytes, bytes.len())?;
    let mut previous_end = PAYLOAD_START;
    for range in &ranges {
        if bytes[previous_end..range.start]
            .iter()
            .any(|byte| *byte != 0)
        {
            return Err(err("invalid section padding"));
        }
        previous_end = range.end;
    }
    if *blake3::hash(&bytes[HEADER_BYTES..]).as_bytes() != digest {
        return Err(err("package integrity digest mismatch"));
    }
    Ok(CheckedSections {
        contents: ranges.map(|range| &bytes[range]),
        digest,
    })
}

pub(super) fn checked_slice(bytes: &[u8], offset: u64, len: u64) -> Result<&[u8], Error> {
    let range = offset
        .checked_add(len)
        .and_then(|end| Some(usize::try_from(offset).ok()?..usize::try_from(end).ok()?))
        .ok_or_else(|| err("file range overflow"))?;
    bytes
        .get(range)
        .ok_or_else(|| err("file range lies outside its section"))
}

#[derive(Default)]
pub(super) struct Writer(pub Vec<u8>);

impl Writer {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn count(&mut self, len: usize) -> Result<(), Error> {
        self.u32(small(len)?);
        Ok(())
    }

    pub fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    pub fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    pub fn u16(&mut self, value: u16) {
        self.bytes(&value.to_le_bytes());
    }

    pub fn u32(&mut self, value: u32) {
        self.bytes(&value.to_le_bytes());
    }

    pub fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }

    pub fn f32(&mut self, value: f32) {
        self.u32(if value == 0.0 { 0 } else { value.to_bits() });
    }

    pub fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let (prefix, rest) = self
            .bytes
            .split_at_checked(len)
            .ok_or_else(|| err("truncated section or body"))?;
        self.bytes = rest;
        Ok(prefix)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub fn count(&mut self, minimum_bytes_per_item: usize) -> Result<usize, Error> {
        debug_assert_ne!(minimum_bytes_per_item, 0);
        let value = self.u32()?;
        if value == MISSING || value as usize > self.bytes.len() / minimum_bytes_per_item {
            return Err(err("item count exceeds the remaining section or body"));
        }
        Ok(value as usize)
    }

    pub fn finish(self) -> Result<(), Error> {
        if !self.bytes.is_empty() {
            return Err(err("unexpected trailing bytes in section or body"));
        }
        Ok(())
    }

    pub fn u8(&mut self) -> Result<u8, Error> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    pub fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub fn f32(&mut self) -> Result<f32, Error> {
        let bits = self.u32()?;
        let value = f32::from_bits(bits);
        if bits == (-0.0_f32).to_bits() || !value.is_finite() {
            return Err(err("noncanonical or nonfinite binary32 value"));
        }
        Ok(value)
    }

    pub fn bool(&mut self) -> Result<bool, Error> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(err("invalid boolean")),
        }
    }
}

#[derive(Default)]
pub(super) struct StringWriter {
    strings: Vec<Arc<str>>,
    symbols: HashMap<Arc<str>, u32>,
}

impl StringWriter {
    pub fn intern(&mut self, text: &str) -> Result<u32, Error> {
        if let Some(slot) = self.symbols.get(text) {
            return Ok(*slot);
        }
        let slot = small(self.strings.len())?;
        let text: Arc<str> = text.into();
        self.symbols.insert(text.clone(), slot);
        self.strings.push(text);
        Ok(slot)
    }

    pub fn finish(self) -> Result<Writer, Error> {
        let mut out = Writer::default();
        out.count(self.strings.len())?;
        for string in self.strings {
            out.count(string.len())?;
            out.bytes(string.as_bytes());
        }
        Ok(out)
    }
}

pub(super) struct Strings(Vec<Arc<str>>);

impl Strings {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let mut reader = Reader::new(bytes);
        let count = reader.count(4)?;
        let mut strings = Vec::with_capacity(count);
        let mut seen = std::collections::HashSet::with_capacity(count);
        for _ in 0..count {
            let len = reader.count(1)?;
            let text: Arc<str> = std::str::from_utf8(reader.take(len)?)
                .map_err(|_| err("invalid UTF-8 string"))?
                .into();
            if !seen.insert(text.clone()) {
                return Err(err("duplicate string table entry"));
            }
            strings.push(text);
        }
        reader.finish()?;
        Ok(Self(strings))
    }

    pub fn get(&self, slot: u32) -> Result<&Arc<str>, Error> {
        self.0
            .get(slot as usize)
            .ok_or_else(|| err(format!("invalid string slot {slot}")))
    }
}
