//! Canonical cache of reconciled packed placement inputs.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    CellPlacements, HlodGroupCell, HlodPageIngestion, HlodPlacementIndex, HlodReadBudget,
    HlodRequest, HlodScope, PageReceipt, PlacementPageId, PlacementPages, ResourceFingerprint, Vfs,
    WorldError, group_fingerprints, invalid, required_bases, resource_io, validate_id,
    validate_placement_ids,
};

const MAGIC: &[u8; 8] = b"MNDHLOD\0";
const VERSION: u32 = 1;
const NAME: &str = "HLOD placement cache";

/// A historical dependency baseline from a locally managed derived store. Its
/// checksum detects corruption. The input reconciliation checks current source
/// receipts before using any summary. Keep this store outside authored mod mounts.
pub struct HlodPlacementCache {
    index: HlodPlacementIndex,
}

impl HlodPlacementCache {
    /// Encode an accepted packed placement index within the supplied metadata grant.
    /// The current owner's request and compiled products are absent from the format.
    pub fn encode(index: &HlodPlacementIndex, max_bytes: u64) -> Result<Vec<u8>, WorldError> {
        let pages = index
            .pages
            .as_ref()
            .ok_or_else(|| invalid("HLOD placement cache requires a packed placement index"))?;
        let mut output = Encoder::new(max_bytes);
        output.put(MAGIC)?;
        output.put(&VERSION.to_le_bytes())?;
        output.id(&index.world)?;
        output.id(&index.space)?;
        let scope = index.scope;
        output.put(&[u8::from(scope.parents) | (u8::from(scope.rectangle.is_some()) << 1)])?;
        if let Some([min, max]) = scope.rectangle {
            output.coord(min)?;
            output.coord(max)?;
        }
        output.count(index.cells.len())?;
        for (&cell, summary) in &index.cells {
            output.coord(cell)?;
            output.put(&summary.fingerprint)?;
            output.count(summary.bases.len())?;
            for base in &summary.bases {
                output.id(base)?;
            }
            output.count(summary.ids.len())?;
            for id in summary.ids.iter() {
                output.id(id)?;
            }
            let receipts = &pages[&cell];
            output.count(receipts.len())?;
            for receipt in receipts {
                output.count(receipt.rows)?;
                output.number(receipt.fingerprint.len)?;
                output.put(&receipt.fingerprint.digest)?;
                output.put(&receipt.validation)?;
            }
        }
        output.count(index.bases.len())?;
        for (id, fingerprint) in &index.bases {
            output.id(id)?;
            output.put(fingerprint)?;
        }
        output.count(index.groups.len())?;
        for (cell, fingerprint) in &index.groups {
            let (tag, coord) = match *cell {
                HlodGroupCell::Cell(coord) => (0, coord),
                HlodGroupCell::Parent(coord) => (1, coord),
            };
            output.put(&[tag])?;
            output.coord(coord)?;
            output.put(fingerprint)?;
        }
        let checksum = blake3::hash(&output.bytes);
        output.put(checksum.as_bytes())?;
        Ok(output.bytes)
    }

    /// Read the isolated derived cache key within a separate metadata I/O grant.
    pub fn read(derived: &Vfs, key: &str, max_bytes: u64) -> Result<Self, WorldError> {
        let len = derived
            .resource_len(key)
            .map_err(|error| resource_io(key, error))?;
        if len > max_bytes {
            return Err(invalid(
                "HLOD placement cache exceeds its metadata read grant",
            ));
        }
        let read = derived
            .read_range_exact_measured(key, 0..len, len)
            .map_err(|error| resource_io(key, error))?;
        Self::decode(&read.bytes, max_bytes)
    }

    pub fn decode(bytes: &[u8], max_bytes: u64) -> Result<Self, WorldError> {
        if bytes.len() as u64 > max_bytes {
            return Err(invalid(
                "HLOD placement cache exceeds its metadata read grant",
            ));
        }
        let mut input = Decoder { bytes };
        if &input.fixed::<8>()? != MAGIC {
            return Err(invalid("invalid HLOD placement cache header"));
        }
        let found = u32::from_le_bytes(input.fixed()?);
        if found != VERSION {
            return Err(WorldError::Version {
                record: NAME,
                found,
                expected: VERSION,
            });
        }
        let payload_end = bytes
            .len()
            .checked_sub(blake3::OUT_LEN)
            .filter(|&end| end >= MAGIC.len() + size_of::<u32>())
            .ok_or_else(|| invalid("truncated HLOD placement cache checksum"))?;
        let (body, checksum) = bytes.split_at(payload_end);
        if blake3::hash(body).as_bytes().as_slice() != checksum {
            return Err(invalid("HLOD placement cache checksum mismatch"));
        }
        input.bytes = &body[MAGIC.len() + size_of::<u32>()..];

        let world = input.id()?;
        let space = input.id()?;
        let flags = input.fixed::<1>()?[0];
        let rectangle = match flags {
            0 | 1 => None,
            2 | 3 => {
                let min = input.coord()?;
                let max = input.coord()?;
                if (0..2).any(|axis| min[axis] > max[axis]) {
                    return Err(invalid("inverted HLOD placement cache scope"));
                }
                Some([min, max])
            }
            _ => return Err(invalid("invalid HLOD placement cache scope flags")),
        };
        let scope = HlodScope {
            rectangle,
            parents: flags & 1 != 0,
        };
        let mut cells = BTreeMap::new();
        let mut pages = BTreeMap::new();
        // Each cell has a coordinate, one digest, and at least three list lengths.
        for _ in 0..input.count(88)? {
            let coord = input.coord()?;
            if !scope.contains(coord)
                || cells
                    .last_key_value()
                    .is_some_and(|(prev, _)| prev >= &coord)
            {
                return Err(invalid("unordered or unselected HLOD placement cache cell"));
            }
            let fingerprint = input.fixed()?;
            let bases: BTreeSet<_> = input.ordered_ids()?.into_iter().collect();
            let ids = input.ordered_ids()?;
            let receipts = input.receipts(coord, ids.len())?;
            if bases.is_empty() || ids.is_empty() || receipts.is_empty() {
                return Err(invalid("empty HLOD placement cache cell"));
            }
            pages.insert(coord, receipts);
            cells.insert(
                coord,
                CellPlacements {
                    fingerprint,
                    bases,
                    ids: ids.into_iter().map(String::into_boxed_str).collect(),
                },
            );
        }
        let mut bases = BTreeMap::new();
        for _ in 0..input.count(37)? {
            let id = input.id()?;
            if bases.last_key_value().is_some_and(|(prev, _)| prev >= &id) {
                return Err(invalid("unordered HLOD placement cache base IDs"));
            }
            bases.insert(id, input.fixed()?);
        }
        let mut groups = BTreeMap::new();
        for _ in 0..input.count(65)? {
            let tag = input.fixed::<1>()?[0];
            let coord = input.coord()?;
            let group = match tag {
                0 => HlodGroupCell::Cell(coord),
                1 => HlodGroupCell::Parent(coord),
                _ => return Err(invalid("invalid HLOD placement cache group type")),
            };
            if groups
                .last_key_value()
                .is_some_and(|(prev, _)| prev >= &group)
            {
                return Err(invalid("unordered HLOD placement cache groups"));
            }
            groups.insert(group, input.fixed()?);
        }
        if !input.bytes.is_empty() {
            return Err(invalid("trailing HLOD placement cache data"));
        }
        let index = HlodPlacementIndex {
            world,
            space,
            scope,
            cells,
            bases,
            groups,
            // A decoded baseline has no active owner. Its request cannot reach accept().
            request: HlodRequest {
                source_generation: 0,
                sequence: 0,
            },
            pages: Some(pages),
        };
        if !index.bases.keys().eq(required_bases(&index).iter())
            || index.groups != group_fingerprints(&index)
        {
            return Err(invalid("inconsistent HLOD placement cache dependencies"));
        }
        validate_placement_ids(&index, None)?;
        Ok(Self { index })
    }

    /// Start a fresh request without a live predecessor. Cached dependencies
    /// inform the change set. The result is publishable only after current
    /// reconciliation completes and its request still matches the live owner.
    pub fn ingest<'a, F>(
        &'a self,
        pages: &'a PlacementPages,
        scope: HlodScope,
        request: HlodRequest,
        max_cell_input_bytes: u64,
        base_fingerprint: F,
    ) -> Result<HlodPageIngestion<'a, F>, WorldError>
    where
        F: FnMut(&str, &mut HlodReadBudget) -> Result<[u8; 32], WorldError>,
    {
        let mut ingestion = HlodPageIngestion::new(
            pages,
            scope,
            request,
            Some(&self.index),
            max_cell_input_bytes,
            base_fingerprint,
        )?;
        ingestion.previous_is_live = false;
        Ok(ingestion)
    }
}

struct Encoder {
    bytes: Vec<u8>,
    limit: usize,
}

impl Encoder {
    fn new(max_bytes: u64) -> Self {
        Self {
            bytes: Vec::new(),
            limit: usize::try_from(max_bytes).unwrap_or(usize::MAX),
        }
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), WorldError> {
        let needed = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .filter(|&len| len <= self.limit)
            .ok_or_else(|| invalid("HLOD placement cache exceeds its metadata write grant"))?;
        if needed > self.bytes.capacity() {
            let capacity = needed
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(|error| invalid(format!("allocate HLOD placement cache: {error}")))?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn number(&mut self, value: u64) -> Result<(), WorldError> {
        self.put(&value.to_le_bytes())
    }

    fn count(&mut self, value: usize) -> Result<(), WorldError> {
        self.number(value as u64)
    }

    fn coord(&mut self, [x, z]: [i128; 2]) -> Result<(), WorldError> {
        self.put(&x.to_le_bytes())?;
        self.put(&z.to_le_bytes())
    }

    fn id(&mut self, id: &str) -> Result<(), WorldError> {
        let len =
            u32::try_from(id.len()).map_err(|_| invalid("HLOD placement cache ID too long"))?;
        self.put(&len.to_le_bytes())?;
        self.put(id.as_bytes())
    }
}

struct Decoder<'a> {
    bytes: &'a [u8],
}

impl<'a> Decoder<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], WorldError> {
        let (taken, remaining) = self
            .bytes
            .split_at_checked(len)
            .ok_or_else(|| invalid("truncated HLOD placement cache"))?;
        self.bytes = remaining;
        Ok(taken)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], WorldError> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.take(N)?);
        Ok(bytes)
    }

    fn number(&mut self) -> Result<u64, WorldError> {
        Ok(u64::from_le_bytes(self.fixed()?))
    }

    fn count(&mut self, min_bytes: usize) -> Result<usize, WorldError> {
        usize::try_from(self.number()?)
            .ok()
            .filter(|&count| count <= self.bytes.len() / min_bytes)
            .ok_or_else(|| invalid("invalid HLOD placement cache list length"))
    }

    fn coord(&mut self) -> Result<[i128; 2], WorldError> {
        Ok([
            i128::from_le_bytes(self.fixed()?),
            i128::from_le_bytes(self.fixed()?),
        ])
    }

    fn id(&mut self) -> Result<String, WorldError> {
        let len = u32::from_le_bytes(self.fixed()?) as usize;
        let id = std::str::from_utf8(self.take(len)?)
            .map_err(|_| invalid("HLOD placement cache ID is not UTF-8"))?;
        validate_id(id)?;
        Ok(id.to_owned())
    }

    fn ordered_ids(&mut self) -> Result<Vec<String>, WorldError> {
        let mut ids = Vec::new();
        for _ in 0..self.count(5)? {
            let id = self.id()?;
            if ids.last().is_some_and(|prev| prev >= &id) {
                return Err(invalid("unordered HLOD placement cache IDs"));
            }
            ids.push(id);
        }
        Ok(ids)
    }

    fn receipts(
        &mut self,
        cell: [i128; 2],
        member_count: usize,
    ) -> Result<Vec<PageReceipt>, WorldError> {
        let mut total = 0usize;
        let mut receipts = Vec::new();
        for shard in 0..self.count(80)? {
            let rows = usize::try_from(self.number()?)
                .ok()
                .filter(|&rows| rows > 0 && rows <= member_count)
                .ok_or_else(|| invalid("invalid HLOD placement cache page row count"))?;
            total = total
                .checked_add(rows)
                .filter(|&total| total <= member_count)
                .ok_or_else(|| invalid("HLOD placement cache page rows exceed member count"))?;
            let len = self.number()?;
            if len == 0 {
                return Err(invalid("invalid HLOD placement cache page body length"));
            }
            receipts.push(PageReceipt {
                id: PlacementPageId {
                    cell,
                    shard: shard as u64,
                },
                rows,
                fingerprint: ResourceFingerprint {
                    len,
                    digest: self.fixed()?,
                },
                validation: self.fixed()?,
            });
        }
        if total != member_count {
            return Err(invalid(
                "inconsistent HLOD placement cache page member counts",
            ));
        }
        Ok(receipts)
    }
}
