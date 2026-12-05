//! Layered logical resources and immutable on-disk pack snapshots.
mod catalog;
mod publish;

pub use publish::{
    DeltaPublication, DeltaPublishStats, PrivatePackReconciliation, PrivatePackScrub,
    PublicationGuard, PublishStats, lock_private_pack_reconciliation_if_current, publish,
    publish_delta, publish_delta_growth_if_current, publish_delta_guarded,
    publish_delta_if_current, publish_private_mirror, repair_private_delta,
    repair_private_delta_growth_guarded, repair_private_delta_growth_if_current,
    repair_private_delta_guarded, repair_private_delta_if_current, scrub_private_pack_if_current,
};

use catalog::{Catalog, Entry};
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File, Metadata},
    io::{self, Read, Seek, SeekFrom, Write},
    ops::{ControlFlow, Range},
    path::{Path, PathBuf},
    sync::Arc,
};

const BLOCK: usize = 64 * 1024;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn argument(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Validates one portable, canonical relative logical path.
pub fn validate_key(key: &str) -> io::Result<()> {
    if key.len() > u16::MAX.into() {
        return Err(argument("logical key too long"));
    }
    for component in key.split('/') {
        let stem = component.split('.').next().unwrap_or_default();
        let device = matches!(stem, "aux" | "con" | "prn" | "nul")
            || ["com", "lpt"].iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .is_some_and(|s| matches!(s.as_bytes(), [b'1'..=b'9']))
            });
        if component.is_empty()
            || component.len() > 255
            || component.ends_with('.')
            || device
            || !component
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        {
            return Err(argument("invalid canonical resource name"));
        }
    }
    Ok(())
}

fn check_node(meta: &Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid("reparse point in mount"));
        }
    }
    if !(meta.is_file() || meta.is_dir()) {
        return Err(invalid("link or special file in mount"));
    }
    Ok(())
}

fn root_dir(root: &Path) -> io::Result<PathBuf> {
    let root = root.canonicalize()?;
    if !root.is_dir() {
        return Err(argument("mount root must be a directory"));
    }
    Ok(root)
}

#[derive(Clone)]
enum Backend {
    Loose,
    Packed(Catalog),
}

#[derive(Clone)]
pub struct Mount {
    root: PathBuf,
    backend: Arc<Backend>,
    catalog_digest: Option<catalog::Digest>,
}

/// Check retained packed catalogue entries against physical shard lengths.
/// A batch checks each shard once. Normal resource reads still verify bytes.
pub struct PackedExtents<'a> {
    root: &'a Path,
    catalogue: &'a Catalog,
    lengths: HashMap<catalog::Digest, Option<u64>>,
}

impl PackedExtents<'_> {
    pub fn fingerprint(&mut self, key: &str) -> io::Result<Option<ResourceFingerprint>> {
        let Some(entry) = self.catalogue.get(key) else {
            return Ok(None);
        };
        let length = match self.lengths.entry(entry.shard) {
            std::collections::hash_map::Entry::Occupied(value) => *value.get(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let path = self.root.join(catalog::shard_name(entry.shard));
                let length = match fs::symlink_metadata(path) {
                    Ok(metadata) if metadata.is_file() && check_node(&metadata).is_ok() => {
                        Some(metadata.len())
                    }
                    Ok(_) => None,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                };
                *slot.insert(length)
            }
        };
        Ok(length
            .filter(|&len| entry.offset + entry.len <= len)
            .map(|_| ResourceFingerprint {
                len: entry.len,
                digest: entry.digest,
            }))
    }
}

impl Mount {
    pub fn loose(root: &Path) -> io::Result<Self> {
        Ok(Self {
            root: root_dir(root)?,
            backend: Arc::new(Backend::Loose),
            catalog_digest: None,
        })
    }
    pub fn packed(root: &Path) -> io::Result<Self> {
        Self::packed_with(root, publish::Current::Unconditional)
    }

    /// Copy a packed catalog into memory, interrupting a lock wait when the
    /// caller's request is withdrawn. The predicate must be cheap and sticky.
    pub fn packed_if_current(root: &Path, current: impl Fn() -> bool) -> io::Result<Self> {
        Self::packed_with(root, publish::Current::Request(&current))
    }

    fn packed_with(root: &Path, current: publish::Current<'_>) -> io::Result<Self> {
        current.check()?;
        let root = root_dir(root)?;
        // Windows cannot replace an open destination on all supported volumes.
        // This lock is held only while a mount copies the index into memory.
        let gate = root.join(catalog::LOCK);
        check_node(&fs::symlink_metadata(&gate)?)?;
        let gate = File::open(gate)?;
        current.lock_shared(&gate)?;
        let index = root.join(catalog::ACTIVE);
        check_node(&fs::symlink_metadata(&index)?)?;
        let (entries, digest) = catalog::open(&index)?;
        current.check()?;
        Ok(Self {
            root,
            backend: Arc::new(Backend::Packed(entries)),
            catalog_digest: Some(digest),
        })
    }

    /// Identity of the checked packed catalogue, including shard locations.
    pub fn catalog_digest(&self) -> Option<[u8; 32]> {
        self.catalog_digest
    }

    pub fn packed_extents(&self) -> Option<PackedExtents<'_>> {
        match self.backend.as_ref() {
            Backend::Packed(catalogue) => Some(PackedExtents {
                root: &self.root,
                catalogue,
                lengths: HashMap::new(),
            }),
            Backend::Loose => None,
        }
    }

    /// Identity of the canonical directory, independent of its active catalogue.
    pub fn root_identity(&self) -> [u8; 32] {
        blake3::derive_key(
            "mundus.vfs/mount-root/v1",
            self.root.as_os_str().as_encoded_bytes(),
        )
    }

    fn resolve(&self, key: &str) -> io::Result<Option<ResourceLocation<'_>>> {
        match self.backend.as_ref() {
            Backend::Packed(catalog) => {
                let Some(entry) = catalog.get(key) else {
                    let directory = format!("{key}/");
                    let is_directory = catalog
                        .range(directory.clone()..)
                        .next()
                        .is_some_and(|(first, _)| first.starts_with(&directory));
                    let parent_is_file = key
                        .match_indices('/')
                        .any(|(i, _)| catalog.contains_key(&key[..i]));
                    if is_directory || parent_is_file {
                        return Err(invalid(&format!("file/directory conflict resolving {key}")));
                    }
                    return Ok(None);
                };
                Ok(Some(ResourceLocation::Packed {
                    root: &self.root,
                    entry,
                }))
            }
            Backend::Loose => {
                let mut path = self.root.clone();
                let mut components = key.split('/').peekable();
                while let Some(component) = components.next() {
                    path.push(component);
                    let meta = match fs::symlink_metadata(&path) {
                        Ok(meta) => meta,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                        Err(err) => return Err(err),
                    };
                    check_node(&meta)?;
                    if meta.is_dir() != components.peek().is_some() {
                        // Only files occupy the namespace. Check descendants only
                        // for an exact directory match, stopping at the first file.
                        if meta.is_dir()
                            && self
                                .walk_loose(key, |_| ControlFlow::Break(()))?
                                .is_continue()
                        {
                            return Ok(None);
                        }
                        return Err(invalid(&format!("file/directory conflict resolving {key}")));
                    }
                }
                // NTFS may resolve a case-folded name or an 8.3 alias.
                #[cfg(windows)]
                if path.canonicalize()?.as_os_str() != path.as_os_str() {
                    return Err(invalid("loose resource alias"));
                }
                let file = File::open(path)?;
                let len = file.metadata()?.len();
                Ok(Some(ResourceLocation::Loose(Resource {
                    file,
                    offset: 0,
                    len,
                    entry: None,
                })))
            }
        }
    }

    fn keys(&self, keys: &mut BTreeSet<String>) -> io::Result<()> {
        match self.backend.as_ref() {
            Backend::Packed(catalog) => keys.extend(catalog.keys().cloned()),
            Backend::Loose => {
                let _ = self.walk_loose("", |key| {
                    keys.insert(key);
                    ControlFlow::Continue(())
                })?;
            }
        }
        Ok(())
    }

    fn walk_loose(
        &self,
        prefix: &str,
        mut visit: impl FnMut(String) -> ControlFlow<()>,
    ) -> io::Result<ControlFlow<()>> {
        let mut dirs = vec![prefix.to_owned()];
        while let Some(prefix) = dirs.pop() {
            for item in fs::read_dir(self.root.join(&prefix))? {
                let item = item?;
                let name = item
                    .file_name()
                    .into_string()
                    .map_err(|_| invalid("non-UTF8 filename"))?;
                let key = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                validate_key(&key)?;
                let meta = fs::symlink_metadata(item.path())?;
                check_node(&meta)?;
                if meta.is_dir() {
                    dirs.push(key);
                } else if visit(key).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

#[derive(Clone)]
pub struct Vfs {
    mounts: Vec<Mount>,
    authored_mounts: usize,
}

#[derive(Debug)]
pub struct RangeRead {
    pub bytes: Vec<u8>,
    /// Payload bytes read, including whole intersecting pack integrity blocks.
    pub payload_bytes_read: u64,
}

/// Byte buffers that may overlap during a range read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RangeReadMemoryBound {
    pub output_bytes: u64,
    /// One packed integrity block at most. Loose reads use no verification buffer.
    pub verification_scratch_bytes: u64,
}

/// Content identity of an effective logical resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceFingerprint {
    pub len: u64,
    /// BLAKE3 of the resource payload.
    pub digest: [u8; 32],
}

impl ResourceFingerprint {
    /// Compute the content identity of a resource body already in memory.
    #[inline]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u64,
            digest: *blake3::hash(bytes).as_bytes(),
        }
    }
}

/// A content fingerprint and the payload I/O needed to obtain it.
#[derive(Debug)]
pub struct FingerprintRead {
    pub fingerprint: ResourceFingerprint,
    /// Position of the winning mount in this VFS. Later mounts have higher priority.
    pub mount_index: usize,
    /// Payload bytes read by the fingerprint operation. A packed winner uses its catalog entry.
    pub payload_bytes_read: u64,
}

impl Vfs {
    /// All visible resources come from immutable catalogs held by this VFS.
    pub fn is_packed_snapshot(&self) -> bool {
        !self.mounts.is_empty()
            && self
                .mounts
                .iter()
                .all(|mount| matches!(mount.backend.as_ref(), Backend::Packed(_)))
    }

    /// Both readers use the same immutable catalogs, including private overlays and precedence.
    pub fn shares_packed_snapshot(&self, other: &Self) -> bool {
        self.authored_mounts == other.authored_mounts
            && self.mounts.len() == other.mounts.len()
            && self.is_packed_snapshot()
            && self
                .mounts
                .iter()
                .zip(&other.mounts)
                .all(|(a, b)| Arc::ptr_eq(&a.backend, &b.backend))
    }

    /// Binds derived data to the authored packed catalogs in mount order.
    /// Certified private mounts and entries under `derived_prefix` add no
    /// source identity. Mutable loose mounts have no stamp.
    pub fn packed_input_digest(&self, derived_prefix: &str) -> Option<[u8; 32]> {
        let mut stamp = blake3::Hasher::new_derive_key("mundus.vfs/packed-input/v1");
        for mount in &self.mounts[..self.authored_mounts] {
            let Backend::Packed(catalog) = mount.backend.as_ref() else {
                return None;
            };
            let mut layer = blake3::Hasher::new();
            let mut records = 0u64;
            for (key, entry) in catalog
                .iter()
                .filter(|(key, _)| !key.starts_with(derived_prefix))
            {
                layer.update(&(key.len() as u64).to_le_bytes());
                layer.update(key.as_bytes());
                layer.update(&entry.len.to_le_bytes());
                layer.update(&entry.digest);
                records += 1;
            }
            if records > 0 {
                stamp.update(layer.finalize().as_bytes());
            }
        }
        Some(*stamp.finalize().as_bytes())
    }

    pub fn new(mounts: Vec<Mount>) -> Self {
        Self {
            authored_mounts: mounts.len(),
            mounts,
        }
    }

    /// Read each authored layer independently while retaining its open catalog.
    /// Logical declarations may need to inspect suppliers hidden by VFS precedence.
    pub fn authored_layers(&self) -> impl Iterator<Item = Self> + '_ {
        self.mounts[..self.authored_mounts]
            .iter()
            .map(|mount| Self::new(vec![mount.clone()]))
    }

    /// Pin one package's mount for reads relative to the selected source file.
    pub fn authored_layer(&self, index: usize) -> Option<Self> {
        self.mounts[..self.authored_mounts]
            .get(index)
            .map(|mount| Self::new(vec![mount.clone()]))
    }

    /// Locate a public file replacement among the specified package mounts.
    /// A conflicting namespace or an unreadable winner is an error.
    pub fn winning_authored_mount(
        &self,
        key: &str,
        mounts: Range<usize>,
    ) -> io::Result<Option<usize>> {
        validate_key(key)?;
        let start = mounts.start;
        let layers = self.mounts[..self.authored_mounts]
            .get(mounts)
            .ok_or_else(|| argument("invalid authored mount range"))?;
        for (index, layer) in layers.iter().enumerate().rev() {
            if layer.resolve(key)?.is_some() {
                return Ok(Some(start + index));
            }
        }
        Ok(None)
    }

    /// Pin the exact packed winner even when another resource comes from a loose mount.
    pub fn packed_resource_snapshot(&self, key: &str) -> io::Result<Option<Self>> {
        let (index, location) = self.resolve(key)?;
        Ok(match location {
            ResourceLocation::Packed { .. } => Some(Self::new(vec![self.mounts[index].clone()])),
            ResourceLocation::Loose(_) => None,
        })
    }

    pub fn with_authored_mount(&self, mount: Mount) -> Self {
        let mut next = self.clone();
        next.mounts.insert(self.authored_mounts, mount);
        next.authored_mounts += 1;
        next
    }

    /// Add immutable importer outputs. Their cache catalog is not an authored
    /// input and may only serve the generated resource namespace.
    pub fn with_private_native_resources(&self, mount: Mount) -> io::Result<Self> {
        if !is_native_resource_pack(&mount) {
            return Err(argument("expected a packed native-resources namespace"));
        }
        if self.mounts[self.authored_mounts..]
            .iter()
            .any(is_native_resource_pack)
        {
            return Err(argument("native resources are already mounted"));
        }
        let mut next = self.clone();
        next.mounts.push(mount);
        Ok(next)
    }

    /// Append the checked terrain products of the accepted profile without
    /// making their cache an authored source for other product owners.
    pub fn with_private_terrain(&self, mount: Mount) -> io::Result<Self> {
        if !is_terrain_pack(&mount) {
            return Err(argument("expected a packed prepared terrain namespace"));
        }
        let mut next = self.clone();
        if let Some(position) = next.mounts[next.authored_mounts..]
            .iter()
            .position(is_terrain_pack)
        {
            next.mounts.remove(next.authored_mounts + position);
        }
        next.mounts.push(mount);
        Ok(next)
    }

    /// Match the exact snapshots originally used to construct this VFS in the
    /// same precedence order, including when it holds private derived data.
    pub fn matches_authored_mounts(&self, mounts: &[Mount]) -> bool {
        self.authored_mounts == mounts.len()
            && self.mounts[..self.authored_mounts]
                .iter()
                .zip(mounts)
                .all(|(used, original)| {
                    used.root == original.root && Arc::ptr_eq(&used.backend, &original.backend)
                })
    }

    /// Append verified private forest output without including it in authored
    /// input identity. It may shadow only the matching far-geometry catalog
    /// and mesh bodies. Authoritative sources must be mounted with `new`.
    pub fn with_private_forest_geometry(
        &self,
        mount: Mount,
        world: &str,
        profile: &str,
    ) -> io::Result<Self> {
        if !self.is_packed_snapshot()
            || !self.mounts[self.authored_mounts..]
                .iter()
                .all(|mount| is_native_resource_pack(mount) || is_terrain_pack(mount))
            || world.contains('/')
            || profile.contains('/')
        {
            return Err(argument(
                "private forest geometry requires a packed world and one profile",
            ));
        }
        let namespace = format!("forest-geometry/{world}/{profile}");
        validate_key(&namespace)?;
        let prefix = format!("{namespace}/");
        let marker = format!("{prefix}index.json");
        for (separator, _) in marker.match_indices('/') {
            if self
                .first_packed_file_mount(&marker[..separator])?
                .is_some()
            {
                return Err(argument(
                    "private forest geometry has an authored file ancestor",
                ));
            }
        }
        let Backend::Packed(catalog) = mount.backend.as_ref() else {
            return Err(argument("private forest geometry must be packed"));
        };
        if !catalog.contains_key(&marker)
            || catalog.keys().any(|key| {
                key != &marker
                    && !key
                        .strip_prefix(&prefix)
                        .and_then(|name| name.strip_suffix(".mesh"))
                        .is_some_and(|base| !base.is_empty() && !base.contains('/'))
            })
        {
            return Err(argument(
                "private forest geometry contains a missing marker or a foreign key",
            ));
        }
        let mut effective = self.clone();
        effective.mounts.push(mount);
        Ok(effective)
    }

    fn resolve(&self, key: &str) -> io::Result<(usize, ResourceLocation<'_>)> {
        validate_key(key)?;
        for (index, mount) in self.mounts.iter().enumerate().rev() {
            if let Some(resource) = mount.resolve(key)? {
                return Ok((index, resource));
            }
        }
        Err(io::Error::new(io::ErrorKind::NotFound, key.to_owned()))
    }

    fn locate(&self, key: &str) -> io::Result<Resource<'_>> {
        match self.resolve(key)?.1 {
            ResourceLocation::Packed { root, entry } => Resource::packed(root, key, entry),
            ResourceLocation::Loose(resource) => Ok(resource),
        }
    }

    /// Sorted, deduplicated logical keys visible across all mounts.
    pub fn keys(&self) -> io::Result<Vec<String>> {
        let mut keys = BTreeSet::new();
        for mount in &self.mounts {
            mount.keys(&mut keys)?;
        }
        if self.mounts.len() > 1 {
            for key in &keys {
                if key
                    .match_indices('/')
                    .any(|(i, _)| keys.contains(&key[..i]))
                {
                    return Err(invalid(&format!("file/directory conflict resolving {key}")));
                }
            }
        }
        Ok(keys.into_iter().collect())
    }

    /// Complete distinct winners below one canonical directory in immutable mounts.
    /// Visit only the matching catalog ranges. A conflicting file cannot hide a subtree.
    pub fn packed_directory_keys(
        &self,
        directory: &str,
        max_keys: usize,
    ) -> io::Result<Vec<String>> {
        if !self.is_packed_snapshot() {
            return Err(argument("directory lookup requires packed mounts"));
        }
        self.packed_directory_keys_from(directory, 0, max_keys)
    }

    /// Find the first packed catalog that explicitly records this logical file.
    /// This reports original ownership, independently of the effective winner.
    pub fn first_packed_file_mount(&self, key: &str) -> io::Result<Option<usize>> {
        validate_key(key)?;
        Ok(self.mounts.iter().position(|mount| {
            matches!(mount.backend.as_ref(), Backend::Packed(catalog) if catalog.contains_key(key))
        }))
    }

    /// Inspect a suffix of the existing packed catalogs without opening payloads.
    /// Loose mounts are skipped. Returned keys are candidates; callers still
    /// resolve each effective winner through the full VFS.
    pub fn packed_directory_keys_from(
        &self,
        directory: &str,
        first_mount: usize,
        max_keys: usize,
    ) -> io::Result<Vec<String>> {
        validate_key(directory)?;
        let prefix = format!("{directory}/");
        let mut keys = BTreeSet::new();
        for mount in self.mounts.iter().skip(first_mount) {
            let Backend::Packed(catalog) = mount.backend.as_ref() else {
                continue;
            };
            if catalog.contains_key(directory)
                || directory
                    .match_indices('/')
                    .any(|(i, _)| catalog.contains_key(&directory[..i]))
            {
                return Err(invalid("packed directory conflicts with a file"));
            }
            for (key, _) in catalog
                .range(prefix.clone()..)
                .take_while(|(key, _)| key.starts_with(&prefix))
            {
                keys.insert(key.clone());
                if keys.len() > max_keys {
                    return Err(argument("packed directory exceeds key budget"));
                }
            }
        }
        for key in &keys {
            if key
                .match_indices('/')
                .any(|(i, _)| keys.contains(&key[..i]))
            {
                return Err(invalid("packed directory contains conflicting keys"));
            }
        }
        Ok(keys.into_iter().collect())
    }

    pub fn read(&self, key: &str) -> io::Result<Vec<u8>> {
        let mut resource = self.locate(key)?;
        Ok(resource.bytes(0..resource.len)?.bytes)
    }

    /// Half-open range relative to the resource; out-of-bounds requests fail.
    pub fn read_range(&self, key: &str, range: Range<u64>) -> io::Result<Vec<u8>> {
        Ok(self.read_range_measured(key, range)?.bytes)
    }

    /// Read a resource-relative range and report how many payload bytes were read.
    pub fn read_range_measured(&self, key: &str, range: Range<u64>) -> io::Result<RangeRead> {
        self.locate(key)?.bytes(range)
    }

    /// Check the full resource length and read the range from that same open resource.
    /// The returned count measures VFS payload bytes, including packed integrity blocks.
    pub fn read_range_exact_measured(
        &self,
        key: &str,
        range: Range<u64>,
        expected_len: u64,
    ) -> io::Result<RangeRead> {
        self.locate_exact(key, expected_len)?.bytes(range)
    }

    /// Get the visible resource's length without reading its payload.
    pub fn resource_len(&self, key: &str) -> io::Result<u64> {
        Ok(self.locate(key)?.len)
    }

    /// Get the byte length and BLAKE3 digest of the same logical winner as [`Self::read`].
    ///
    /// For a packed winner this reads the mounted catalog entry. Shard damage or
    /// absence is checked by normal resource reads, which open and validate payloads.
    /// For a loose winner the opened file must fit `max_payload_bytes`. Its bytes are
    /// hashed with a bounded buffer. A caller publishing derived output must fence
    /// loose mutations or verify that the bytes used match the recorded fingerprint.
    pub fn resource_fingerprint(
        &self,
        key: &str,
        max_payload_bytes: u64,
    ) -> io::Result<FingerprintRead> {
        let (mount_index, resource) = self.resolve(key)?;
        let (fingerprint, payload_bytes_read) = match resource {
            ResourceLocation::Packed { entry, .. } => (
                ResourceFingerprint {
                    len: entry.len,
                    digest: entry.digest,
                },
                0,
            ),
            ResourceLocation::Loose(mut resource) => {
                let len = resource.len;
                if len > max_payload_bytes {
                    return Err(argument("loose resource exceeds fingerprint read budget"));
                }
                let mut hash = blake3::Hasher::new();
                let payload_bytes_read = resource.visit(0..len, |bytes| {
                    hash.update(bytes);
                    Ok(())
                })?;
                (
                    ResourceFingerprint {
                        len,
                        digest: *hash.finalize().as_bytes(),
                    },
                    payload_bytes_read,
                )
            }
        };
        Ok(FingerprintRead {
            fingerprint,
            mount_index,
            payload_bytes_read,
        })
    }

    /// Maximum payload bytes read from either mount type, without performing I/O.
    pub fn range_read_bound(range: Range<u64>, resource_len: u64) -> Option<u64> {
        range_len(&range, resource_len)?;
        let span = packed_read_span(range, resource_len);
        Some(span.end - span.start)
    }

    /// Bounds the payload buffers for either mount type without performing I/O.
    /// The scratch bound assumes a packed winner and covers one block at a time.
    /// This counts requested buffer bytes, excluding allocator overhead and fixed hash state.
    pub fn range_read_memory_bound(
        range: Range<u64>,
        resource_len: u64,
    ) -> Option<RangeReadMemoryBound> {
        let output_bytes = range_len(&range, resource_len)?;
        let span = packed_read_span(range, resource_len);
        Some(RangeReadMemoryBound {
            output_bytes,
            verification_scratch_bytes: (span.end - span.start).min(BLOCK as u64),
        })
    }

    /// Streams and validates a complete resource, using bounded payload memory.
    pub fn copy_to(&self, key: &str, output: &mut impl Write) -> io::Result<u64> {
        let mut resource = self.locate(key)?;
        resource.visit(0..resource.len, |bytes| output.write_all(bytes))
    }

    /// Stream a complete resource only when its length matches the format metadata.
    pub fn copy_exact_to(
        &self,
        key: &str,
        expected_len: u64,
        output: &mut impl Write,
    ) -> io::Result<()> {
        self.locate_exact(key, expected_len)?
            .visit(0..expected_len, |bytes| output.write_all(bytes))?;
        Ok(())
    }

    fn locate_exact(&self, key: &str, expected_len: u64) -> io::Result<Resource<'_>> {
        let resource = self.locate(key)?;
        if resource.len != expected_len {
            return Err(invalid(&format!(
                "{key}: expected {expected_len} payload bytes, found {}",
                resource.len
            )));
        }
        Ok(resource)
    }
}

fn is_native_resource_pack(mount: &Mount) -> bool {
    let Backend::Packed(catalog) = mount.backend.as_ref() else {
        return false;
    };
    // The catalog is ordered. Its endpoints prove the whole range shares the prefix.
    [catalog.first_key_value(), catalog.last_key_value()]
        .into_iter()
        .all(|entry| entry.is_some_and(|(key, _)| key.starts_with("native-resources/")))
}

fn is_terrain_pack(mount: &Mount) -> bool {
    let Backend::Packed(catalog) = mount.backend.as_ref() else {
        return false;
    };
    const MARKER: &str = "terrain-prepared/index.json";
    catalog.contains_key(MARKER)
        && catalog
            .keys()
            .all(|key| key == MARKER || (key.starts_with("terrain/") && key.ends_with(".terrain")))
}

fn range_len(range: &Range<u64>, resource_len: u64) -> Option<u64> {
    if range.end > resource_len {
        return None;
    }
    range.end.checked_sub(range.start)
}

fn packed_read_span(range: Range<u64>, resource_len: u64) -> Range<u64> {
    if range.is_empty() {
        return range;
    }
    let block = BLOCK as u64;
    let first = range.start / block * block;
    let last = (range.end - 1) / block * block;
    first..last.saturating_add(block).min(resource_len)
}

fn reserve_byte_buffer(capacity: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(io::Error::other)?;
    Ok(bytes)
}

enum ResourceLocation<'a> {
    Packed { root: &'a Path, entry: &'a Entry },
    Loose(Resource<'a>),
}

struct Resource<'a> {
    file: File,
    offset: u64,
    len: u64,
    entry: Option<&'a Entry>,
}

impl<'a> Resource<'a> {
    fn packed(root: &Path, key: &str, entry: &'a Entry) -> io::Result<Self> {
        let name = catalog::shard_name(entry.shard);
        let path = root.join(&name);
        let context = |err: io::Error| {
            let kind = if err.kind() == io::ErrorKind::NotFound {
                io::ErrorKind::InvalidData
            } else {
                err.kind()
            };
            io::Error::new(
                kind,
                format!("resource {key} refers to shard {name}: {err}"),
            )
        };
        let meta = fs::symlink_metadata(&path).map_err(context)?;
        check_node(&meta)?;
        if !meta.is_file() {
            return Err(invalid(&format!("shard for {key} must be a regular file")));
        }
        let file = File::open(path).map_err(context)?;
        if entry.offset + entry.len > file.metadata()?.len() {
            return Err(invalid(&format!("truncated shard for {key}")));
        }
        Ok(Self {
            file,
            offset: entry.offset,
            len: entry.len,
            entry: Some(entry),
        })
    }
    fn bytes(&mut self, range: Range<u64>) -> io::Result<RangeRead> {
        let len = range_len(&range, self.len).ok_or_else(|| argument("invalid resource range"))?;
        let capacity = usize::try_from(len).map_err(|_| argument("resource range is too large"))?;
        let mut bytes = reserve_byte_buffer(capacity)?;
        let payload_bytes_read = if self.entry.is_some() {
            self.visit(range, |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            })?
        } else {
            if len != 0 {
                self.file.seek(SeekFrom::Start(self.offset + range.start))?;
                bytes.resize(capacity, 0);
                self.file.read_exact(&mut bytes)?;
            }
            len
        };
        Ok(RangeRead {
            bytes,
            payload_bytes_read,
        })
    }

    fn visit(
        &mut self,
        range: Range<u64>,
        mut accept: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<u64> {
        if range_len(&range, self.len).is_none() {
            return Err(argument("invalid resource range"));
        }
        if range.is_empty() {
            return Ok(0);
        }
        let block = BLOCK as u64;
        let packed = self.entry.is_some();
        let mut whole_hash =
            (packed && self.len > block && range == (0..self.len)).then(blake3::Hasher::new);
        let span = if packed {
            packed_read_span(range.clone(), self.len)
        } else {
            range.clone()
        };
        let mut pos = span.start;
        self.file.seek(SeekFrom::Start(self.offset + pos))?;
        let buffer_len = (span.end - pos).min(block) as usize;
        let mut buf = reserve_byte_buffer(buffer_len)?;
        buf.resize(buffer_len, 0);
        while pos < span.end {
            let size = (span.end - pos).min(block) as usize;
            let bytes = &mut buf[..size];
            self.file.read_exact(bytes)?;
            if let Some(entry) = self.entry {
                let expected = if entry.blocks.is_empty() {
                    &entry.digest
                } else {
                    &entry.blocks[(pos / block) as usize]
                };
                if blake3::hash(bytes).as_bytes() != expected {
                    return Err(invalid("resource digest mismatch"));
                }
                if let Some(hash) = &mut whole_hash {
                    hash.update(bytes);
                }
            }
            let start = range.start.saturating_sub(pos) as usize;
            let end = (range.end - pos).min(size as u64) as usize;
            accept(&bytes[start..end])?;
            pos += size as u64;
        }
        if let (Some(hash), Some(entry)) = (whole_hash, self.entry)
            && hash.finalize().as_bytes() != &entry.digest
        {
            return Err(invalid("whole resource digest mismatch"));
        }
        Ok(pos - span.start)
    }
}
