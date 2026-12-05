use std::{cell::Cell, collections::BTreeMap, io, ops::Range};

use mundus_records::{PackageId, RecordKey};
use mundus_vfs::{ResourceFingerprint, Vfs, validate_key};

use super::{AcceptedSource, invalid};

const PRIVATE_PREFIX: &str = "native-resources";

pub(super) struct Sources<'a> {
    vfs: &'a Vfs,
    owners: &'a BTreeMap<PackageId, Range<usize>>,
    paths: &'a BTreeMap<RecordKey, String>,
    mount_count: usize,
    fingerprint_read_bytes: Cell<u64>,
    decode_read_bytes: Cell<u64>,
    budget: u64,
}

pub(super) struct Source<'a> {
    vfs: Vfs,
    pub mount: usize,
    pub fingerprint: ResourceFingerprint,
    key: String,
    decode_read_bytes: &'a Cell<u64>,
    budget: u64,
}

impl<'a> Sources<'a> {
    pub fn new(
        vfs: &'a Vfs,
        owners: &'a BTreeMap<PackageId, Range<usize>>,
        paths: &'a BTreeMap<RecordKey, String>,
        budget: u64,
    ) -> io::Result<Self> {
        let mount_count = vfs.authored_layers().count();
        let mut ranges: Vec<_> = owners.values().filter(|range| !range.is_empty()).collect();
        ranges.sort_unstable_by_key(|range| range.start);
        if owners
            .values()
            .any(|range| range.start > range.end || range.end > mount_count)
            || ranges
                .windows(2)
                .any(|ranges| ranges[0] != ranges[1] && ranges[0].end > ranges[1].start)
        {
            return Err(invalid("invalid resource package mount ranges"));
        }
        for (key, path) in paths {
            authored_key(path).map_err(|error| {
                invalid(format!("{key} public resource path {path:?}: {error}"))
            })?;
        }
        Ok(Self {
            vfs,
            owners,
            paths,
            mount_count,
            fingerprint_read_bytes: Cell::new(0),
            decode_read_bytes: Cell::new(0),
            budget,
        })
    }

    pub fn accepted(&self, source: &Source<'_>, provider: &PackageId) -> AcceptedSource {
        let package = self
            .owners
            .get(provider)
            .filter(|range| range.contains(&source.mount))
            .map(|_| provider.clone())
            .or_else(|| {
                self.owners
                    .iter()
                    .find(|(_, range)| range.contains(&source.mount))
                    .map(|(owner, _)| owner.clone())
            });
        AcceptedSource {
            mount: source.mount,
            path: source.key.clone(),
            fingerprint: source.fingerprint,
            provider: package,
        }
    }

    pub fn read_bytes(&self) -> (u64, u64) {
        (
            self.fingerprint_read_bytes.get(),
            self.decode_read_bytes.get(),
        )
    }

    pub fn public(
        &self,
        key: &RecordKey,
        provider: &PackageId,
        declared: &str,
    ) -> io::Result<Source<'_>> {
        self.resolve_public(key, provider, declared)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("{key} record provider {provider}: {error}"),
                )
            })
    }

    fn resolve_public(
        &self,
        key: &RecordKey,
        provider: &PackageId,
        declared: &str,
    ) -> io::Result<Source<'_>> {
        authored_key(declared)?;
        let owned = self
            .owners
            .get(provider)
            .ok_or_else(|| invalid(format!("no accepted assets mount for {provider}")))?;
        let public = self
            .paths
            .get(key)
            .ok_or_else(|| invalid("missing origin public resource path"))?;
        if let Some(index) = self
            .vfs
            .winning_authored_mount(public, owned.end..self.mount_count)?
        {
            return self.private(index, public.clone());
        }
        let index = self
            .vfs
            .winning_authored_mount(declared, owned.clone())?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing winning source {declared:?}"),
                )
            })?;
        self.private(index, declared.to_owned())
    }

    pub fn private(&self, mount: usize, key: String) -> io::Result<Source<'_>> {
        let vfs = self
            .vfs
            .authored_layer(mount)
            .ok_or_else(|| invalid("winning resource mount is outside its snapshot"))?;
        let read = vfs.resource_fingerprint(&key, u64::MAX).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("mount {mount} source {key:?}: {error}"),
            )
        })?;
        self.fingerprint_read_bytes.set(
            self.fingerprint_read_bytes
                .get()
                .saturating_add(read.payload_bytes_read),
        );
        let fingerprint = read.fingerprint;
        Ok(Source {
            vfs,
            mount,
            fingerprint,
            key,
            decode_read_bytes: &self.decode_read_bytes,
            budget: self.budget,
        })
    }
}

impl Source<'_> {
    pub fn decode_budget(&self) -> u64 {
        self.budget.saturating_sub(self.fingerprint.len)
    }

    pub fn read(&self) -> io::Result<Vec<u8>> {
        let len = self.fingerprint.len;
        let read_bytes = if self.vfs.is_packed_snapshot() {
            packed_read_bytes(len)
        } else {
            len
        };
        if read_bytes > self.budget {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                format!(
                    "source {:?} requires {} bytes before decoding; current source grant is {} bytes",
                    self.key, read_bytes, self.budget
                ),
            ));
        }
        let read = self.vfs.read_range_exact_measured(
            &self.key,
            0..self.fingerprint.len,
            self.fingerprint.len,
        )?;
        self.decode_read_bytes.set(
            self.decode_read_bytes
                .get()
                .saturating_add(read.payload_bytes_read),
        );
        let bytes = read.bytes;
        if ResourceFingerprint::from_bytes(&bytes) != self.fingerprint {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("source {:?} changed during resource preparation", self.key),
            ));
        }
        Ok(bytes)
    }

    pub fn diagnostic(&self, key: &RecordKey, error: io::Error) -> io::Error {
        io::Error::new(
            error.kind(),
            format!("{key}, mount {} source {:?}: {error}", self.mount, self.key),
        )
    }

    pub fn relative(&self, uri: &str) -> io::Result<String> {
        relative(&self.key, uri)
    }

    pub fn normalized_bindings<'a>(
        &self,
        bindings: &'a BTreeMap<String, RecordKey>,
    ) -> io::Result<BTreeMap<String, &'a RecordKey>> {
        let mut normalized = BTreeMap::new();
        for (uri, key) in bindings {
            let path = self.relative(uri)?;
            if normalized.insert(path, key).is_some() {
                return Err(invalid(format!("ambiguous URI binding {uri:?}")));
            }
        }
        Ok(normalized)
    }
}

pub(super) fn packed_read_bytes(len: u64) -> u64 {
    let bound = Vfs::range_read_memory_bound(0..len, len).expect("complete resource byte range");
    bound
        .output_bytes
        .saturating_add(bound.verification_scratch_bytes)
}

fn authored_key(key: &str) -> io::Result<()> {
    validate_key(key)?;
    if key == PRIVATE_PREFIX || key.starts_with("native-resources/") {
        return Err(invalid(
            "authored resource uses the private native resource namespace",
        ));
    }
    Ok(())
}

fn relative(model_key: &str, uri: &str) -> io::Result<String> {
    let bad_uri = || invalid(format!("invalid package-relative GLB URI {uri:?}"));
    let mut decoded = Vec::with_capacity(uri.len());
    let mut bytes = uri.bytes();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let high = bytes.next().and_then(hex_digit).ok_or_else(bad_uri)?;
            let low = bytes.next().and_then(hex_digit).ok_or_else(bad_uri)?;
            let value = high * 16 + low;
            if !value.is_ascii_alphanumeric() && !b"-._~".contains(&value) {
                return Err(bad_uri());
            }
            value
        } else {
            byte
        };
        decoded.push(byte);
    }
    let decoded = std::str::from_utf8(&decoded).map_err(|_| bad_uri())?;
    let (parent, _) = model_key.rsplit_once('/').unwrap_or(("", model_key));
    let mut components: Vec<_> = parent.split('/').filter(|part| !part.is_empty()).collect();
    let mut parts = decoded.split('/').peekable();
    while let Some(part) = parts.next() {
        match part {
            "." if parts.peek().is_some() => {}
            ".." if parts.peek().is_some() && components.pop().is_some() => {}
            "" | "." | ".." => return Err(bad_uri()),
            part => components.push(part),
        }
    }
    let key = components.join("/");
    authored_key(&key).map_err(|_| bad_uri())?;
    Ok(key)
}

fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_vfs::Mount;

    #[test]
    fn relative_paths_use_the_winning_package_location() {
        assert_eq!(
            relative("models/stone/cloud.glb", "../../textures/./c%6flor.png").unwrap(),
            "textures/color.png",
        );
        for uri in [
            "../../../outside.png",
            "/root.png",
            "//network/file",
            "file:local",
            "a%2fb.png",
            "a\\b.png",
            "a.png?query",
            "a//b.png",
            "a/..",
            "",
        ] {
            assert!(relative("models/stone/cloud.glb", uri).is_err(), "{uri}");
        }
    }

    #[test]
    fn public_replacements_obey_record_provider_and_private_uri_obeys_mount() {
        let package = |id: &str| id.parse::<PackageId>().unwrap();
        let key = "test.origin:0x1".parse::<RecordKey>().unwrap();
        let source_root = tempfile::tempdir().unwrap();
        let origin = source_root.path().join("origin");
        let winner = source_root.path().join("winner");
        let replacer = source_root.path().join("replacer");
        for root in [&origin, &winner, &replacer] {
            std::fs::create_dir_all(root.join("public")).unwrap();
        }
        std::fs::write(origin.join("public/a.glb"), b"origin").unwrap();
        std::fs::write(winner.join("declared.glb"), b"explicit put").unwrap();
        std::fs::write(winner.join("public/a.glb"), b"same package alias").unwrap();
        std::fs::write(winner.join("public/private.png"), b"wrong package").unwrap();
        std::fs::write(replacer.join("public/a.glb"), b"file-only replacement").unwrap();
        std::fs::write(replacer.join("public/private.png"), b"private").unwrap();

        let owners = BTreeMap::from([
            (package("test.origin"), 0..1),
            (package("test.winner"), 1..2),
        ]);
        let paths = BTreeMap::from([(key.clone(), "public/a.glb".to_owned())]);
        let vfs = Vfs::new(vec![
            Mount::loose(&origin).unwrap(),
            Mount::loose(&winner).unwrap(),
        ]);
        let base = Sources::new(&vfs, &owners, &paths, 1024).unwrap();
        let explicit = base
            .public(&key, &package("test.winner"), "declared.glb")
            .unwrap();
        assert_eq!(explicit.read().unwrap(), b"explicit put");

        let packed = source_root.path().join("packed");
        let replacer = Mount::loose(&replacer).unwrap();
        mundus_vfs::publish(&Vfs::new(vec![replacer.clone()]), &packed).unwrap();
        for mount in [replacer, Mount::packed(&packed).unwrap()] {
            let vfs = vfs.with_authored_mount(mount);
            let sources = Sources::new(&vfs, &owners, &paths, 1024).unwrap();
            let selected = sources
                .public(&key, &package("test.winner"), "declared.glb")
                .unwrap();
            assert_eq!(selected.read().unwrap(), b"file-only replacement");
            let neighbor = selected.relative("private.png").unwrap();
            assert_eq!(
                sources
                    .private(selected.mount, neighbor)
                    .unwrap()
                    .read()
                    .unwrap(),
                b"private"
            );
        }
    }
}
