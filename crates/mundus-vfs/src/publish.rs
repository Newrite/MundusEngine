use crate::{
    BLOCK, Backend, Resource, ResourceFingerprint, Vfs, argument,
    catalog::{self, Catalog, Digest, Entry},
    check_node, invalid, validate_key,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufWriter, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Mutex, OnceLock},
    thread,
    time::Duration,
};
use tempfile::NamedTempFile;

mod mirror;
pub use mirror::publish_private_mirror;

const SHARD_TARGET: u64 = 16 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct PublishStats {
    pub reused_entries: usize,
    /// Logical entries written, including aliases of a written range.
    pub written_entries: usize,
    /// Bytes streamed into candidate shards, excluding catalog metadata.
    pub written_bytes: u64,
    pub new_shards: usize,
    /// Existing content-addressed files restored from independently verified staged bytes.
    pub restored_shards: usize,
    /// Source payload received while comparing or copying candidate entries.
    pub source_payload_bytes_read: u64,
    /// Readback from previously written immutable shards.
    pub retained_payload_bytes_read: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Publication {
    Strict,
    PrivateRepair,
    PrivateSnapshot(Option<Digest>),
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

    fn finish(
        self,
        dir: &Path,
        catalog: &mut Catalog,
        stats: &mut PublishStats,
        mode: Publication,
    ) -> io::Result<()> {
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
                let read = io::copy(&mut File::open(&path)?, &mut hash)?;
                stats.retained_payload_bytes_read =
                    stats.retained_payload_bytes_read.saturating_add(read);
                if hash.finalize().as_bytes() != &digest {
                    if mode == Publication::Strict {
                        return Err(invalid("existing content-addressed shard is damaged"));
                    }
                    let mut actual = blake3::Hasher::new();
                    io::copy(&mut File::open(e.file.path())?, &mut actual)?;
                    if actual.finalize().as_bytes() != &digest {
                        return Err(invalid("staged private repair shard failed verification"));
                    }
                    e.file.persist(&path).map_err(|err| err.error)?;
                    stats.restored_shards += 1;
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

/// Separate worker cancellation from the source proof at physical publication.
#[derive(Clone, Copy)]
pub struct PublicationGuard<'a> {
    current: &'a dyn Fn() -> bool,
    verify_source: &'a dyn Fn() -> bool,
}

impl<'a> PublicationGuard<'a> {
    /// `current` is a cheap, sticky cancellation check. `verify_source` is
    /// evaluated only at the catalogue commit boundary, under both locks.
    pub fn new(current: &'a dyn Fn() -> bool, verify_source: &'a dyn Fn() -> bool) -> Self {
        Self {
            current,
            verify_source,
        }
    }

    pub fn request_only(current: &'a dyn Fn() -> bool) -> Self {
        Self::new(current, &|| true)
    }

    pub fn is_current(self) -> bool {
        (self.current)()
    }
}

#[derive(Clone, Copy)]
pub(super) enum Current<'a> {
    Unconditional,
    Request(&'a dyn Fn() -> bool),
    Guarded(PublicationGuard<'a>),
}

impl Current<'_> {
    pub(super) fn check(self) -> io::Result<()> {
        let current = match self {
            Self::Unconditional => true,
            Self::Request(current) => current(),
            Self::Guarded(guard) => guard.is_current(),
        };
        if !current {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "pack source request was withdrawn",
            ));
        }
        Ok(())
    }

    fn check_commit(self) -> io::Result<()> {
        self.check()?;
        if let Self::Guarded(guard) = self
            && !(guard.verify_source)()
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "pack source proof expired before publication",
            ));
        }
        self.check()
    }

    fn lock(self, file: &File) -> io::Result<()> {
        match self {
            Self::Unconditional => file.lock(),
            _ => self.wait_for_lock(|| file.try_lock()),
        }
    }

    pub(super) fn lock_shared(self, file: &File) -> io::Result<()> {
        match self {
            Self::Unconditional => file.lock_shared(),
            _ => self.wait_for_lock(|| file.try_lock_shared()),
        }
    }

    fn wait_for_lock(self, attempt: impl Fn() -> Result<(), TryLockError>) -> io::Result<()> {
        // A held external lock must not keep a withdrawn request at the head
        // of the caller's work queue.
        loop {
            self.check()?;
            match attempt() {
                Ok(()) => return self.check(),
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }
}

fn open_for_publish(
    source: &Vfs,
    output: &Path,
    current: Current<'_>,
) -> io::Result<(PathBuf, File, Option<(Catalog, Digest)>)> {
    open_for_publish_with_recovery(source, output, current, false)
}

fn open_for_publish_with_recovery(
    source: &Vfs,
    output: &Path,
    current: Current<'_>,
    recover_catalog: bool,
) -> io::Result<(PathBuf, File, Option<(Catalog, Digest)>)> {
    current.check()?;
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
    current.lock(&lock)?;
    let active = output.join(catalog::ACTIVE);
    let previous = match fs::symlink_metadata(&active) {
        Ok(meta) => {
            check_node(&meta)?;
            match catalog::open(&active) {
                Ok(previous) => Some(previous),
                Err(error)
                    if recover_catalog
                        && matches!(
                            error.kind(),
                            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                        ) =>
                {
                    None
                }
                Err(error) => return Err(error),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    Ok((output, lock, previous))
}

/// Keeps competing reconciliation attempts from repeatedly replacing each
/// other's dependencies. Individual catalogue commits still take their own locks.
pub struct PrivatePackReconciliation {
    _lock: File,
}

pub fn lock_private_pack_reconciliation_if_current(
    output: &Path,
    current: impl Fn() -> bool,
) -> io::Result<PrivatePackReconciliation> {
    let current = Current::Request(&current);
    current.check()?;
    let output = destination(output)?;
    fs::create_dir_all(&output)?;
    let lock = lock_file(&output.join("reconcile.lock"))?;
    current.lock(&lock)?;
    Ok(PrivatePackReconciliation { _lock: lock })
}

fn replace_catalog(output: &Path, temp: NamedTempFile, current: Current<'_>) -> io::Result<()> {
    temp.as_file().sync_all()?;
    let gate = lock_file(&output.join(catalog::LOCK))?;
    current.lock(&gate)?;
    sync_dir(output)?;
    let active = output.join(catalog::ACTIVE);
    current.check_commit()?;
    temp.persist(&active).map_err(|e| {
        io::Error::new(
            e.error.kind(),
            format!("replace {}: {}", active.display(), e.error),
        )
    })?;
    sync_dir(output)
}

fn append_candidate(
    output: &Path,
    catalog: &mut Catalog,
    pending: &mut Option<Shard>,
    stats: &mut PublishStats,
    key: String,
    input: &mut Resource<'_>,
    mode: Publication,
) -> io::Result<()> {
    if pending
        .as_ref()
        .is_some_and(|s| s.len.saturating_add(input.len) > SHARD_TARGET)
    {
        pending
            .take()
            .unwrap()
            .finish(output, catalog, stats, mode)?;
    }
    let shard = match pending {
        Some(shard) => shard,
        slot @ None => slot.insert(Shard::new(output)?),
    };
    shard.append(key, input)?;
    stats.written_entries += 1;
    stats.written_bytes = stats
        .written_bytes
        .checked_add(input.len)
        .ok_or_else(|| invalid("dataset too large"))?;
    stats.source_payload_bytes_read = stats.source_payload_bytes_read.saturating_add(input.len);
    Ok(())
}

/// Publishes the complete resolved source namespace. Publishers to one output
/// serialize. Open packed mounts retain their original immutable shards.
pub fn publish(source: &Vfs, output: &Path) -> io::Result<PublishStats> {
    publish_namespace(source, output, Publication::Strict)
}

fn publish_namespace(source: &Vfs, output: &Path, mode: Publication) -> io::Result<PublishStats> {
    let private = mode == Publication::PrivateRepair;
    let (output, _lock, previous) =
        open_for_publish_with_recovery(source, output, Current::Unconditional, private)?;
    let mut changed = previous.is_none();
    let mut previous = previous.map(|(entries, _)| entries).unwrap_or_default();
    let mut next = Catalog::new();
    let mut pending: Option<Shard> = None;
    let mut stats = PublishStats::default();
    let mut stamps = if private {
        mirror::check_existing(&output, &mut previous, &mut stats, &mut changed)?
    } else {
        mirror::Receipt::default()
    };
    for key in source.keys()? {
        let mut input = source.locate(&key)?;
        if let Some(entry) = previous.remove(&key)
            && entry.len == input.len
            && {
                stats.source_payload_bytes_read =
                    stats.source_payload_bytes_read.saturating_add(input.len);
                entry.digest == resource_digest(&mut input)?
            }
        {
            // Validate retained bytes before committing a catalog that references them.
            if !private {
                let mut retained = Resource::packed(&output, &key, &entry)?;
                let read = retained.visit(0..entry.len, |_| Ok(()))?;
                stats.retained_payload_bytes_read =
                    stats.retained_payload_bytes_read.saturating_add(read);
            }
            next.insert(key, entry);
            stats.reused_entries += 1;
            continue;
        }

        changed = true;
        append_candidate(
            &output,
            &mut next,
            &mut pending,
            &mut stats,
            key,
            &mut input,
            mode,
        )?;
    }
    if let Some(shard) = pending {
        shard.finish(&output, &mut next, &mut stats, mode)?;
    }
    if changed || !previous.is_empty() {
        let temp = NamedTempFile::new_in(&output)?;
        catalog::write(&next, temp.as_file())?;
        replace_catalog(&output, temp, Current::Unconditional)?;
    }
    if private {
        mirror::update_receipt(&output, &next, &mut stamps)?;
    }
    Ok(stats)
}

/// A transaction on a dedicated derived pack. Every nonempty transaction
/// includes a new marker in `changed`. Its bytes identify the caller's new
/// manifest. `None` expects the marker to be absent.
pub struct DeltaPublication<'a> {
    pub marker: &'a str,
    pub expected_marker: Option<ResourceFingerprint>,
    pub changed: &'a [&'a str],
    pub removed: &'a [&'a str],
    /// Each (key, source key) names a second catalog entry for a payload
    /// written by this delta. The source key must be in `changed`.
    pub aliases: &'a [(&'a str, &'a str)],
    /// Bounds candidate shard bytes and catalog encoding. Ordinary publication
    /// charges the complete catalog, and offline growth publication charges its increase.
    pub max_written_bytes: u64,
}

#[derive(Debug, Default)]
pub struct DeltaPublishStats {
    /// Reuse counts retained catalog entries. Written bytes count physical payloads.
    pub entries: PublishStats,
    pub removed_entries: usize,
    pub catalog_bytes: u64,
    catalog_digest: Option<Digest>,
}

impl DeltaPublishStats {
    /// Exact catalogue committed by this transaction, or observed by a no-op.
    pub fn catalog_digest(&self) -> Option<[u8; 32]> {
        self.catalog_digest
    }
}

fn entry_fingerprint(entry: &Entry) -> ResourceFingerprint {
    ResourceFingerprint {
        len: entry.len,
        digest: entry.digest,
    }
}

fn delta_limit() -> io::Error {
    argument("delta exceeds the output write budget")
}

struct CatalogWriter<'a> {
    file: &'a File,
    remaining: u64,
}

impl Write for CatalogWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(delta_limit());
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Apply exactly the designated logical keys under the pack's publisher lock.
/// Unlisted resources retain their prior shard entries without payload I/O.
/// The caller owns stable staged inputs and must validate their source revision
/// before publishing. Readers validate immutable payloads on demand. A failed
/// candidate can leave unreferenced immutable shards for later collection.
pub fn publish_delta(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
) -> io::Result<DeltaPublishStats> {
    write_delta(
        staged,
        output,
        delta,
        Publication::Strict,
        Current::Unconditional,
        CatalogCharge::Complete,
    )
}

/// A disk transaction whose owner may withdraw its source request while the
/// publisher waits. Run this operation off the owner thread. The predicate
/// must remain false once revoked and must be cheap enough to poll while
/// either file lock is held by another writer.
///
/// The exact disk predecessor is checked under the publisher lock. The
/// predicate is checked under both locks just before atomic catalog
/// replacement. An edit that races that replacement can leave a valid
/// historical disk snapshot. The owner must check the receipt's request
/// again before selecting it as live.
pub fn publish_delta_if_current(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    current: impl Fn() -> bool,
) -> io::Result<DeltaPublishStats> {
    publish_delta_guarded(
        staged,
        output,
        delta,
        PublicationGuard::request_only(&current),
    )
}

pub fn publish_delta_guarded(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    guard: PublicationGuard<'_>,
) -> io::Result<DeltaPublishStats> {
    write_delta(
        staged,
        output,
        delta,
        Publication::Strict,
        Current::Guarded(guard),
        CatalogCharge::Complete,
    )
}

/// Publish a delta with a budget for new payloads and catalog growth.
/// The complete replacement catalog is still written and counted in the stats.
/// Its predecessor's bytes are funded under the same lock as the marker CAS.
pub fn publish_delta_growth_if_current(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    current: impl Fn() -> bool,
) -> io::Result<DeltaPublishStats> {
    write_delta(
        staged,
        output,
        delta,
        Publication::Strict,
        Current::Request(&current),
        CatalogCharge::Growth,
    )
}

/// Rebuild a private derived pack from independently authenticated inputs. The observed
/// marker is still checked under the publisher lock. Rebuilding unchanged logical data
/// can restore damaged physical bytes without changing their expected content identity.
pub fn repair_private_delta(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
) -> io::Result<DeltaPublishStats> {
    write_delta(
        staged,
        output,
        delta,
        Publication::PrivateRepair,
        Current::Unconditional,
        CatalogCharge::Complete,
    )
}

/// Repair a private pack with the same cancellation and commit boundary as
/// `publish_delta_if_current`.
pub fn repair_private_delta_if_current(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    current: impl Fn() -> bool,
) -> io::Result<DeltaPublishStats> {
    repair_private_delta_guarded(
        staged,
        output,
        delta,
        PublicationGuard::request_only(&current),
    )
}

pub fn repair_private_delta_guarded(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    guard: PublicationGuard<'_>,
) -> io::Result<DeltaPublishStats> {
    write_delta(
        staged,
        output,
        delta,
        Publication::PrivateRepair,
        Current::Guarded(guard),
        CatalogCharge::Complete,
    )
}

/// Publish to a generated store using both its checked catalogue and logical
/// marker as the predecessor. A scrub can remove the marker with its damaged
/// shard. Writers planned before that scrub must start again.
pub fn repair_private_delta_growth_if_current(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    expected_catalog: Option<[u8; 32]>,
    current: impl Fn() -> bool,
) -> io::Result<DeltaPublishStats> {
    repair_private_delta_growth_guarded(
        staged,
        output,
        delta,
        expected_catalog,
        PublicationGuard::request_only(&current),
    )
}

pub fn repair_private_delta_growth_guarded(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    expected_catalog: Option<[u8; 32]>,
    guard: PublicationGuard<'_>,
) -> io::Result<DeltaPublishStats> {
    write_delta(
        staged,
        output,
        delta,
        Publication::PrivateSnapshot(expected_catalog),
        Current::Guarded(guard),
        CatalogCharge::Growth,
    )
}

/// Scope and I/O of a private packed-cache integrity pass.
#[derive(Debug, Default)]
pub struct PrivatePackScrub {
    pub checked_shards: usize,
    pub payload_bytes_read: u64,
    pub damaged_shards: usize,
    pub invalidated_entries: usize,
}

/// Validate each referenced private shard once before trusting retained
/// products. Atomically forget damaged shards' entries and leave their files
/// for existing snapshots. The normal producer can rebuild those products.
/// The request predicate must be cheap and remain false after withdrawal. It
/// can be called concurrently during the scan.
pub fn scrub_private_pack_if_current(
    authored: &Vfs,
    output: &Path,
    current: impl Fn() -> bool + Sync,
) -> io::Result<PrivatePackScrub> {
    let request = Current::Request(&current);
    request.check()?;
    let output = destination(output)?;
    if authored
        .mounts
        .iter()
        .any(|mount| output.starts_with(&mount.root) || mount.root.starts_with(&output))
    {
        return Err(argument("private pack repair overlaps a source mount"));
    }
    if !output.join(catalog::ACTIVE).try_exists()? {
        return Ok(PrivatePackScrub::default());
    }
    let (output, _lock, previous) = open_for_publish(authored, &output, request)?;
    let Some((mut entries, _)) = previous else {
        return Ok(PrivatePackScrub::default());
    };
    let mut shards = BTreeMap::<_, u64>::new();
    for entry in entries.values() {
        let end = entry.offset + entry.len;
        let extent = shards.entry(entry.shard).or_default();
        *extent = (*extent).max(end);
    }
    let (mut stats, damaged) = scan_private_shards(&output, shards, &current)?;
    request.check()?;
    if !damaged.is_empty() {
        let original = entries.len();
        entries.retain(|_, entry| !damaged.contains(&entry.shard));
        stats.invalidated_entries = original - entries.len();
        let candidate = NamedTempFile::new_in(&output)?;
        catalog::write(&entries, candidate.as_file())?;
        replace_catalog(&output, candidate, request)?;
    }
    Ok(stats)
}

fn scan_private_shards(
    output: &Path,
    shards: BTreeMap<Digest, u64>,
    current: &(impl Fn() -> bool + Sync),
) -> io::Result<(PrivatePackScrub, BTreeSet<Digest>)> {
    // Independent opens overlap Windows file-open stalls. Small stores stay on
    // the caller and each additional worker uses one handle and one block buffer.
    let parallelism = if cfg!(windows) {
        thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8)
    } else {
        1
    };
    let worker_count = parallelism.min(shards.len().div_ceil(64)).max(1);
    let pending = Mutex::new(shards.into_iter());
    let failure = OnceLock::new();
    let active = || failure.get().is_none() && current();
    let scan = || {
        let current = Current::Request(&active);
        let mut stats = PrivatePackScrub::default();
        let mut damaged = Vec::new();
        let mut buffer = vec![0; BLOCK];
        loop {
            if let Err(error) = current.check() {
                let _ = failure.set(error);
                break;
            }
            let shard = pending.lock().expect("shard iterator lock").next();
            let Some((digest, extent)) = shard else {
                break;
            };
            stats.checked_shards += 1;
            let path = output.join(catalog::shard_name(digest));
            match checked_shard(&path, digest, extent, &mut buffer, &mut stats, current) {
                Ok(true) => {}
                Ok(false) => damaged.push(digest),
                Err(error) if error.kind() == io::ErrorKind::NotFound => damaged.push(digest),
                Err(error) => {
                    // Store the actual error before peers see the scan stop.
                    let _ = failure.set(error);
                    break;
                }
            }
        }
        (stats, damaged)
    };
    let scans = thread::scope(|scope| {
        let mut workers = Vec::with_capacity(worker_count - 1);
        for _ in 1..worker_count {
            let Ok(worker) = thread::Builder::new()
                .name("pack scrub".into())
                .spawn_scoped(scope, &scan)
            else {
                // The caller and any already started workers can finish the scan.
                break;
            };
            workers.push(worker);
        }
        std::iter::once(scan())
            .chain(
                workers
                    .into_iter()
                    .map(|worker| worker.join().expect("shard scan worker")),
            )
            .collect::<Vec<_>>()
    });
    if let Some(error) = failure.into_inner() {
        return Err(error);
    }
    let mut stats = PrivatePackScrub::default();
    let mut damaged = BTreeSet::new();
    for (scan, rejected) in scans {
        stats.checked_shards += scan.checked_shards;
        stats.payload_bytes_read = stats
            .payload_bytes_read
            .saturating_add(scan.payload_bytes_read);
        damaged.extend(rejected);
    }
    stats.damaged_shards = damaged.len();
    Ok((stats, damaged))
}

fn checked_shard(
    path: &Path,
    digest: Digest,
    extent: u64,
    buffer: &mut [u8],
    stats: &mut PrivatePackScrub,
    current: Current<'_>,
) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    check_node(&metadata)?;
    if !metadata.is_file() || metadata.len() < extent {
        return Ok(false);
    }
    let mut file = File::open(path)?;
    let mut hash = blake3::Hasher::new();
    loop {
        current.check()?;
        let count = file.read(buffer)?;
        if count == 0 {
            return Ok(hash.finalize().as_bytes() == &digest);
        }
        stats.payload_bytes_read = stats.payload_bytes_read.saturating_add(count as u64);
        hash.update(&buffer[..count]);
    }
}

enum CatalogCharge {
    Complete,
    Growth,
}

fn write_delta(
    staged: &Vfs,
    output: &Path,
    delta: DeltaPublication<'_>,
    mode: Publication,
    current: Current<'_>,
    catalog_charge: CatalogCharge,
) -> io::Result<DeltaPublishStats> {
    validate_key(delta.marker)?;
    let mut keys = BTreeMap::new();
    let staged_or_removed = delta
        .changed
        .iter()
        .chain(delta.removed)
        .map(|&key| (key, None));
    let aliases = delta
        .aliases
        .iter()
        .map(|&(key, source)| (key, Some(source)));
    for (key, source) in staged_or_removed.chain(aliases) {
        validate_key(key)?;
        if keys.insert(key, source).is_some() {
            return Err(argument("duplicate or conflicting delta key"));
        }
    }
    if !keys.is_empty() && !delta.changed.contains(&delta.marker) {
        return Err(argument("a delta must replace its manifest marker"));
    }
    for &key in delta.removed {
        keys.remove(key);
    }
    if delta
        .aliases
        .iter()
        .any(|&(_, source)| keys.get(source) != Some(&None))
    {
        return Err(argument("delta alias needs a staged source key"));
    }
    let (output, _lock, previous) = open_for_publish(staged, output, current)?;
    current.check()?;
    let previous_digest = previous.as_ref().map(|(_, digest)| *digest);
    if let Publication::PrivateSnapshot(expected) = mode
        && previous_digest != expected
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "private pack predecessor changed",
        ));
    }
    let prior_catalog_bytes =
        if matches!(catalog_charge, CatalogCharge::Growth) && previous.is_some() {
            fs::metadata(output.join(catalog::ACTIVE))?.len()
        } else {
            0
        };
    let mut next = previous.map(|(entries, _)| entries).unwrap_or_default();
    if next.get(delta.marker).map(entry_fingerprint) != delta.expected_marker {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "delta manifest predecessor changed",
        ));
    }
    let mut stats = DeltaPublishStats::default();
    if keys.is_empty() {
        current.check()?;
        stats.entries.reused_entries = next.len();
        stats.catalog_digest = previous_digest;
        return Ok(stats);
    }
    for &key in delta.removed {
        stats.removed_entries += usize::from(next.remove(key).is_some());
    }
    // The remaining keys are replacements in stable packing order.
    for &key in keys.keys() {
        next.remove(key);
    }
    stats.entries.reused_entries = next.len();

    for &key in keys.keys() {
        let prefix = format!("{key}/");
        if key
            .match_indices('/')
            .any(|(i, _)| next.contains_key(&key[..i]) || keys.contains_key(&key[..i]))
            || next
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(child, _)| child.starts_with(&prefix))
        {
            return Err(argument("delta creates a file/directory conflict"));
        }
    }
    let mut pending = None;
    for (key, source) in keys {
        if source.is_some() {
            continue;
        }
        current.check()?;
        let mut input = staged.locate(key)?;
        if input.len > delta.max_written_bytes - stats.entries.written_bytes {
            return Err(delta_limit());
        }
        append_candidate(
            &output,
            &mut next,
            &mut pending,
            &mut stats.entries,
            key.to_owned(),
            &mut input,
            mode,
        )?;
    }
    if let Some(shard) = pending {
        shard.finish(&output, &mut next, &mut stats.entries, mode)?;
    }
    for &(key, source) in delta.aliases {
        let entry = next
            .get(source)
            .expect("staged alias source was written")
            .clone();
        next.insert(key.to_owned(), entry);
        stats.entries.written_entries += 1;
    }
    if mode == Publication::Strict
        && next.get(delta.marker).map(entry_fingerprint) == delta.expected_marker
    {
        return Err(argument("delta manifest marker did not advance"));
    }
    let budget = (delta.max_written_bytes - stats.entries.written_bytes)
        .checked_add(prior_catalog_bytes)
        .ok_or_else(delta_limit)?;
    let temp = NamedTempFile::new_in(&output)?;
    let mut writer = CatalogWriter {
        file: temp.as_file(),
        remaining: budget,
    };
    let digest = catalog::write(&next, &mut writer)?;
    stats.catalog_bytes = budget - writer.remaining;
    current.check()?;
    replace_catalog(&output, temp, current)?;
    stats.catalog_digest = Some(digest);
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::Instant;

    use super::*;
    use crate::Mount;

    #[test]
    fn private_pack_reconciliation_wait_is_cancellable() {
        let output = tempfile::tempdir().unwrap();
        let first = lock_private_pack_reconciliation_if_current(output.path(), || true).unwrap();
        let checks = std::cell::Cell::new(0);
        let result = lock_private_pack_reconciliation_if_current(output.path(), || {
            checks.set(checks.get() + 1);
            checks.get() < 5
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        assert_eq!(checks.get(), 5);
        assert!(!output.path().join(catalog::ACTIVE).exists());
        drop(first);
        lock_private_pack_reconciliation_if_current(output.path(), || true).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn withdrawn_parallel_scrub_preserves_catalog() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        if thread::available_parallelism()?.get() < 2 {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let output = root.path().join("output");
        fs::create_dir(&source)?;
        fs::create_dir(&output)?;
        let mut entries = Catalog::new();
        for i in 0..128u64 {
            let bytes = i.to_le_bytes();
            let digest = *blake3::hash(&bytes).as_bytes();
            let path = output.join(catalog::shard_name(digest));
            if i == 0 {
                // A valid referenced extent with an appended byte fails the whole-shard check.
                let mut file = File::create(path)?;
                file.write_all(&bytes)?;
                file.write_all(&[0])?;
            } else {
                fs::write(path, bytes)?;
            }
            entries.insert(
                format!("asset/{i}"),
                Entry {
                    shard: digest,
                    offset: 0,
                    len: bytes.len() as u64,
                    digest,
                    blocks: Vec::new(),
                },
            );
        }
        let active = output.join(catalog::ACTIVE);
        catalog::write(&entries, File::create(&active)?)?;
        let original = fs::read(&active)?;
        let authored = Vfs::new(vec![Mount::loose(&source)?]);
        let caller = thread::current().id();
        let withdrawn = AtomicBool::new(false);
        let result = scrub_private_pack_if_current(&authored, &output, || {
            if thread::current().id() != caller {
                withdrawn.store(true, Ordering::Relaxed);
            }
            !withdrawn.load(Ordering::Relaxed)
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read(&active)?, original);

        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(output.join(catalog::shard_name(entries["asset/1"].shard)))?;
        let failure = scrub_private_pack_if_current(&authored, &output, || true).unwrap_err();
        assert_eq!(failure.raw_os_error(), Some(32)); // ERROR_SHARING_VIOLATION
        assert_eq!(fs::read(&active)?, original);
        drop(held);

        let finished = scrub_private_pack_if_current(&authored, &output, || true)?;
        assert_eq!(finished.checked_shards, 128);
        assert_eq!(finished.payload_bytes_read, 128 * 8 + 1);
        assert_eq!(finished.damaged_shards, 1);
        assert_eq!(finished.invalidated_entries, 1);
        let current = Vfs::new(vec![Mount::packed(&output)?]);
        assert_eq!(current.read("asset/1")?, 1u64.to_le_bytes());
        assert_eq!(
            current.read("asset/0").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        Ok(())
    }

    #[test]
    fn withdrawn_delta_waiting_for_catalog_gate_preserves_active_marker() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let output = root.path().join("output");
        fs::create_dir(&source).unwrap();
        let marker = "manifest.json";
        fs::write(source.join(marker), "previous").unwrap();
        let staged = Vfs::new(vec![Mount::loose(&source).unwrap()]);
        publish(&staged, &output).unwrap();
        let original = fs::read(output.join(catalog::ACTIVE)).unwrap();
        let expected_marker = Vfs::new(vec![Mount::packed(&output).unwrap()])
            .resource_fingerprint(marker, 0)
            .unwrap()
            .fingerprint;
        fs::write(source.join(marker), "candidate").unwrap();
        let gate = lock_file(&output.join(catalog::LOCK)).unwrap();
        gate.lock().unwrap();
        let publish_gate = lock_file(&output.join("publish.lock")).unwrap();
        let current = AtomicBool::new(true);
        let checks = AtomicUsize::new(0);

        thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            let (staged_inputs, destination, request, attempts) =
                (&staged, &output, &current, &checks);
            let job = scope.spawn(move || {
                let result = publish_delta_if_current(
                    staged_inputs,
                    destination,
                    DeltaPublication {
                        marker,
                        expected_marker: Some(expected_marker),
                        changed: &[marker],
                        removed: &[],
                        aliases: &[],
                        max_written_bytes: 1 << 20,
                    },
                    || {
                        attempts.fetch_add(1, Ordering::Relaxed);
                        request.load(Ordering::Acquire)
                    },
                );
                sender.send(result).unwrap();
            });
            let until = Instant::now() + Duration::from_secs(5);
            let acquired = loop {
                match publish_gate.try_lock() {
                    Err(TryLockError::WouldBlock) => break true,
                    Ok(()) => publish_gate.unlock().unwrap(),
                    Err(error) => panic!("could not inspect publisher lock: {error}"),
                }
                if Instant::now() >= until {
                    break false;
                }
                thread::sleep(Duration::from_millis(1));
            };
            // Once the publisher holds its first lock, repeated checks prove
            // it has reached the wait on the independently held catalog lock.
            let initial_checks = checks.load(Ordering::Relaxed);
            let until = Instant::now() + Duration::from_secs(5);
            while checks.load(Ordering::Relaxed) < initial_checks + 8 && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
            }
            let waiting = checks.load(Ordering::Relaxed) >= initial_checks + 8;
            current.store(false, Ordering::Release);
            let result = receiver.recv_timeout(Duration::from_secs(5));
            // Drop the external gate before joining even if the publisher
            // failed to observe cancellation.
            drop(gate);
            job.join().unwrap();
            assert!(acquired, "worker did not acquire the publisher lock");
            assert!(waiting, "worker did not wait for the catalog gate");
            assert_eq!(
                result.unwrap().unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
        });

        assert_eq!(fs::read(output.join(catalog::ACTIVE)).unwrap(), original);
    }
}
