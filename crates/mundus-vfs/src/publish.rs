use crate::{
    BLOCK, Backend, Resource, Vfs, argument,
    catalog::{self, Catalog, Digest, Entry},
    check_node, invalid,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

const SHARD_TARGET: u64 = 16 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct PublishStats {
    pub reused_entries: usize,
    pub written_entries: usize,
    /// Bytes streamed into candidate shards, excluding catalog metadata.
    pub written_bytes: u64,
    pub new_shards: usize,
}

struct Shard {
    file: BufWriter<NamedTempFile>,
    hash: blake3::Hasher,
    len: u64,
    entries: Vec<(String, Entry)>,
}

impl Shard {
    fn new(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            file: BufWriter::new(NamedTempFile::new_in(dir)?),
            hash: blake3::Hasher::new(),
            len: 0,
            entries: Vec::new(),
        })
    }

    fn append(&mut self, key: String, source: &mut Resource<'_>) -> io::Result<()> {
        let mut resource_hash = blake3::Hasher::new();
        let mut blocks = Vec::new();
        let multiple_blocks = source.len > BLOCK as u64;
        source.visit(0..source.len, |bytes| {
            resource_hash.update(bytes);
            self.hash.update(bytes);
            if multiple_blocks {
                blocks.push(*blake3::hash(bytes).as_bytes());
            }
            self.file.write_all(bytes)
        })?;
        self.entries.push((
            key,
            Entry {
                shard: [0; 32],
                offset: self.len,
                len: source.len,
                digest: *resource_hash.finalize().as_bytes(),
                blocks,
            },
        ));
        self.len = self
            .len
            .checked_add(source.len)
            .ok_or_else(|| invalid("shard too long"))?;
        Ok(())
    }

    fn finish(self, dir: &Path, catalog: &mut Catalog, stats: &mut PublishStats) -> io::Result<()> {
        let digest = *self.hash.finalize().as_bytes();
        let path = dir.join(catalog::shard_name(digest));
        let file = self.file.into_inner().map_err(|e| e.into_error())?;
        file.as_file().sync_all()?;
        match file.persist_noclobber(&path) {
            Ok(_) => stats.new_shards += 1,
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                // A prior or interrupted publish may already own this immutable name.
                check_node(&fs::symlink_metadata(&path)?)?;
                let mut hash = blake3::Hasher::new();
                io::copy(&mut File::open(&path)?, &mut hash)?;
                if hash.finalize().as_bytes() != &digest {
                    return Err(invalid("existing content-addressed shard is damaged"));
                }
            }
            Err(e) => return Err(e.error),
        }
        for (key, mut entry) in self.entries {
            entry.shard = digest;
            catalog.insert(key, entry);
        }
        Ok(())
    }
}

fn resource_digest(source: &mut Resource<'_>) -> io::Result<Digest> {
    let mut hash = blake3::Hasher::new();
    source.visit(0..source.len, |bytes| {
        hash.update(bytes);
        Ok(())
    })?;
    Ok(*hash.finalize().as_bytes())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn lock_file(path: &Path) -> io::Result<File> {
    match fs::symlink_metadata(path) {
        Ok(meta) => check_node(&meta)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

// Resolve existing directories (including symlinks) and carry along any
// missing suffix before creating it. Process '..' against the resolved parent.
fn destination(path: &Path) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                match resolved.canonicalize() {
                    Ok(path) => resolved = path,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            _ => resolved.push(component.as_os_str()),
        }
    }
    Ok(resolved)
}

/// Publishes the complete resolved source namespace. Publishers to one output
/// serialize. Open packed mounts retain their original immutable shards.
pub fn publish(source: &Vfs, output: &Path) -> io::Result<PublishStats> {
    let output = destination(output)?;
    if source
        .mounts
        .iter()
        .any(|m| matches!(m.backend.as_ref(), Backend::Loose) && output.starts_with(&m.root))
    {
        return Err(argument("pack output overlaps loose input"));
    }
    fs::create_dir_all(&output)?;
    let lock = lock_file(&output.join("publish.lock"))?;
    lock.lock()?;
    let active = output.join(catalog::ACTIVE);
    let previous = match fs::symlink_metadata(&active) {
        Ok(meta) => {
            check_node(&meta)?;
            Some(catalog::open(&active)?)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut changed = previous.is_none();
    let mut previous = previous.unwrap_or_default();
    let mut next = Catalog::new();
    let mut pending: Option<Shard> = None;
    let mut stats = PublishStats::default();
    for key in source.keys()? {
        let mut input = source.locate(&key)?;
        if let Some(entry) = previous.remove(&key)
            && entry.len == input.len
            && entry.digest == resource_digest(&mut input)?
        {
            // Validate retained bytes before committing a catalog that references them.
            let mut retained = Resource::packed(&output, &key, &entry)?;
            retained.visit(0..entry.len, |_| Ok(()))?;
            next.insert(key, entry);
            stats.reused_entries += 1;
            continue;
        }

        changed = true;
        if pending
            .as_ref()
            .is_some_and(|s| s.len.saturating_add(input.len) > SHARD_TARGET)
        {
            pending
                .take()
                .unwrap()
                .finish(&output, &mut next, &mut stats)?;
        }
        let shard = match &mut pending {
            Some(shard) => shard,
            slot @ None => slot.insert(Shard::new(&output)?),
        };
        shard.append(key, &mut input)?;
        stats.written_entries += 1;
        stats.written_bytes = stats
            .written_bytes
            .checked_add(input.len)
            .ok_or_else(|| invalid("dataset too large"))?;
    }
    if let Some(shard) = pending {
        shard.finish(&output, &mut next, &mut stats)?;
    }
    if changed || !previous.is_empty() {
        let temp = NamedTempFile::new_in(&output)?;
        catalog::write(&next, temp.as_file())?;
        temp.as_file().sync_all()?;
        let gate = lock_file(&output.join(catalog::LOCK))?;
        gate.lock()?;
        sync_dir(&output)?;
        temp.persist(&active).map_err(|e| {
            io::Error::new(
                e.error.kind(),
                format!("replace {}: {}", active.display(), e.error),
            )
        })?;
        sync_dir(&output)?;
    }
    Ok(stats)
}
