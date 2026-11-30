use super::{BLOCK, invalid, validate_key};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
};

pub(crate) const ACTIVE: &str = "active.idx";
pub(crate) const LOCK: &str = "catalog.lock";
const MAGIC: &[u8; 8] = b"MUNDUSPK";
const VERSION: u32 = 1;
pub(crate) type Digest = [u8; 32];
pub(crate) type Catalog = BTreeMap<String, Entry>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub shard: Digest,
    pub offset: u64,
    pub len: u64,
    pub digest: Digest,
    // For a single block the resource digest serves both purposes.
    pub blocks: Vec<Digest>,
}

pub(crate) fn shard_name(digest: Digest) -> String {
    format!("{}.raw", blake3::Hash::from_bytes(digest).to_hex())
}

struct Decoder<R> {
    reader: R,
    hash: blake3::Hasher,
}

impl<R: Read> Decoder<R> {
    fn fill(&mut self, bytes: &mut [u8]) -> io::Result<()> {
        self.reader.read_exact(bytes)?;
        self.hash.update(bytes);
        Ok(())
    }
    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        self.fill(&mut bytes)?;
        Ok(bytes)
    }
}

pub(crate) fn open(path: &Path) -> io::Result<(Catalog, Digest)> {
    let mut d = Decoder {
        reader: BufReader::new(File::open(path)?),
        hash: blake3::Hasher::new(),
    };
    if &d.array::<8>()? != MAGIC || u32::from_le_bytes(d.array()?) != VERSION {
        return Err(invalid("unsupported Mundus pack format or version"));
    }
    let count = u64::from_le_bytes(d.array()?);
    let mut catalog = Catalog::new();
    for _ in 0..count {
        let mut key = vec![0; u16::from_le_bytes(d.array()?) as usize];
        d.fill(&mut key)?;
        let key = String::from_utf8(key).map_err(|_| invalid("non-UTF8 key"))?;
        validate_key(&key).map_err(|_| invalid("invalid catalog key"))?;
        if key
            .match_indices('/')
            .any(|(pos, _)| catalog.contains_key(&key[..pos]))
        {
            return Err(invalid("catalog file/directory conflict"));
        }
        if catalog
            .last_key_value()
            .is_some_and(|(last, _)| last >= &key)
        {
            return Err(invalid("unsorted or duplicate catalog key"));
        }
        let shard = d.array()?;
        let offset = u64::from_le_bytes(d.array()?);
        let len = u64::from_le_bytes(d.array()?);
        offset
            .checked_add(len)
            .ok_or_else(|| invalid("overflowing shard range"))?;
        let digest = d.array()?;
        let mut blocks = Vec::new();
        if len > BLOCK as u64 {
            for _ in 0..len.div_ceil(BLOCK as u64) {
                blocks.push(d.array()?);
            }
        }
        if len == 0 && digest != *blake3::hash(&[]).as_bytes() {
            return Err(invalid("invalid empty digest"));
        }
        catalog.insert(
            key,
            Entry {
                shard,
                offset,
                len,
                digest,
                blocks,
            },
        );
    }
    let mut footer = [0; 32];
    d.reader.read_exact(&mut footer)?;
    if footer != *d.hash.finalize().as_bytes() || d.reader.read(&mut [0])? != 0 {
        return Err(invalid("catalog checksum or trailing data"));
    }
    Ok((catalog, footer))
}

pub(crate) fn write(catalog: &Catalog, file: impl Write) -> io::Result<Digest> {
    let mut out = BufWriter::new(file);
    let mut hash = blake3::Hasher::new();
    let mut field = |bytes: &[u8]| -> io::Result<()> {
        out.write_all(bytes)?;
        hash.update(bytes);
        Ok(())
    };
    field(MAGIC)?;
    field(&VERSION.to_le_bytes())?;
    field(&(catalog.len() as u64).to_le_bytes())?;
    for (key, entry) in catalog {
        field(&(key.len() as u16).to_le_bytes())?;
        field(key.as_bytes())?;
        field(&entry.shard)?;
        field(&entry.offset.to_le_bytes())?;
        field(&entry.len.to_le_bytes())?;
        field(&entry.digest)?;
        for digest in &entry.blocks {
            field(digest)?;
        }
    }
    let digest = *hash.finalize().as_bytes();
    out.write_all(&digest)?;
    out.flush()?;
    Ok(digest)
}
