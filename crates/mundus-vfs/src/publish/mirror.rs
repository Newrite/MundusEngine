use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    time::UNIX_EPOCH,
};

use super::{Publication, PublishStats, publish_namespace, scan_private_shards};
use crate::{
    Vfs,
    catalog::{self, Catalog, Digest},
    check_node, invalid,
};

const RECEIPT: &str = "mirror.receipt";
const MAGIC: &[u8] = b"MUNDUSMIRROR1";
const STAMP_BYTES: usize = 32 + 8 + 16;

#[derive(Clone, Copy, PartialEq, Eq)]
struct ShardStamp {
    length: u64,
    modified_nanos: u128,
}

#[derive(Default)]
pub(super) struct Receipt {
    stored: BTreeMap<Digest, ShardStamp>,
    verified: BTreeMap<Digest, ShardStamp>,
}

/// Publish a complete snapshot of an installed loose source into a dedicated
/// private pack. Retained shards with current verification stamps are read only
/// on demand. Missing or changed stamps trigger physical verification.
pub fn publish_private_mirror(source: &Vfs, output: &Path) -> io::Result<PublishStats> {
    publish_namespace(source, output, Publication::PrivateRepair)
}

pub(super) fn check_existing(
    output: &Path,
    previous: &mut Catalog,
    stats: &mut PublishStats,
    changed: &mut bool,
) -> io::Result<Receipt> {
    let extents = shard_extents(previous);
    let mut receipt = Receipt {
        stored: read_receipt(output, extents.len())?,
        ..Default::default()
    };
    let mut suspect = BTreeMap::new();
    for (digest, extent) in extents {
        let stamp = shard_stamp(output, digest)?;
        if stamp.is_none_or(|stamp| {
            stamp.length < extent || receipt.stored.get(&digest) != Some(&stamp)
        }) {
            suspect.insert(digest, extent);
        }
        if let Some(stamp) = stamp {
            receipt.verified.insert(digest, stamp);
        }
    }
    if !suspect.is_empty() {
        let (scrub, damaged) = scan_private_shards(output, suspect, &|| true)?;
        stats.retained_payload_bytes_read = scrub.payload_bytes_read;
        if !damaged.is_empty() {
            *changed = true;
            previous.retain(|_, entry| !damaged.contains(&entry.shard));
            receipt
                .verified
                .retain(|digest, _| !damaged.contains(digest));
        }
    }
    Ok(receipt)
}

pub(super) fn update_receipt(
    output: &Path,
    catalogue: &Catalog,
    receipt: &mut Receipt,
) -> io::Result<()> {
    let mut current = BTreeMap::new();
    for (digest, extent) in shard_extents(catalogue) {
        let stamp = match receipt.verified.get(&digest) {
            Some(stamp) => Some(*stamp),
            None => shard_stamp(output, digest)?,
        };
        if let Some(stamp) = stamp {
            if stamp.length < extent {
                return Err(invalid("truncated private mirror shard after publication"));
            }
            current.insert(digest, stamp);
        }
    }
    if receipt.stored == current {
        return Ok(());
    }
    let mut temporary = tempfile::NamedTempFile::new_in(output)?;
    let mut writer = io::BufWriter::new(temporary.as_file_mut());
    writer.write_all(MAGIC)?;
    for (digest, stamp) in current {
        writer.write_all(&digest)?;
        writer.write_all(&stamp.length.to_le_bytes())?;
        writer.write_all(&stamp.modified_nanos.to_le_bytes())?;
    }
    writer.flush()?;
    drop(writer);
    temporary.as_file().sync_all()?;
    temporary
        .persist(output.join(RECEIPT))
        .map_err(|error| error.error)?;
    Ok(())
}

fn shard_extents(catalogue: &Catalog) -> BTreeMap<Digest, u64> {
    let mut extents = BTreeMap::new();
    for entry in catalogue.values() {
        let extent = extents.entry(entry.shard).or_insert(0_u64);
        *extent = (*extent).max(entry.offset + entry.len);
    }
    extents
}

fn shard_stamp(output: &Path, digest: Digest) -> io::Result<Option<ShardStamp>> {
    let path = output.join(catalog::shard_name(digest));
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    check_node(&metadata)?;
    if !metadata.is_file() {
        return Err(invalid("private mirror shard is not a regular file"));
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    Ok(modified.map(|time| ShardStamp {
        length: metadata.len(),
        modified_nanos: time.as_nanos(),
    }))
}

fn read_receipt(output: &Path, shard_count: usize) -> io::Result<BTreeMap<Digest, ShardStamp>> {
    if shard_count == 0 {
        return Ok(BTreeMap::new());
    }
    let path = output.join(RECEIPT);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    check_node(&metadata)?;
    let max_len = (MAGIC.len() + 1).saturating_add(shard_count.saturating_mul(STAMP_BYTES));
    let mut bytes = Vec::new();
    File::open(path)?
        .take(max_len as u64)
        .read_to_end(&mut bytes)?;
    let Some(stamps) = bytes
        .strip_prefix(MAGIC)
        .filter(|stamps| stamps.len().is_multiple_of(STAMP_BYTES))
        .filter(|_| bytes.len() < max_len)
    else {
        return Ok(BTreeMap::new());
    };
    Ok(stamps
        .chunks_exact(STAMP_BYTES)
        .map(|row| {
            let (digest, stamp) = row.split_at(32);
            let (length, modified_nanos) = stamp.split_at(8);
            (
                digest.try_into().unwrap(),
                ShardStamp {
                    length: u64::from_le_bytes(length.try_into().unwrap()),
                    modified_nanos: u128::from_le_bytes(modified_nanos.try_into().unwrap()),
                },
            )
        })
        .collect())
}
