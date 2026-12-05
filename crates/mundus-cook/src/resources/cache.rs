use std::{
    cell::Cell,
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use mundus_vfs::{
    DeltaPublication, Mount, PrivatePackReconciliation, PublishStats, ResourceFingerprint, Vfs,
    lock_private_pack_reconciliation_if_current, repair_private_delta,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{invalid, source::packed_read_bytes};

const MARKER: &str = "native-resources/version.json";
const VERSION: &[u8] = b"{\"format\":1}";
pub(super) struct Cache {
    pack_path: PathBuf,
    stage: tempfile::TempDir,
    previous: Option<(Mount, Vfs)>,
    changed: BTreeSet<String>,
    read_bytes: Cell<u64>,
    metadata_budget: u64,
    _lock: PrivatePackReconciliation,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt<T> {
    name: String,
    data: T,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Product<T> {
    descriptor: T,
    bytes: u64,
    digest: [u8; 32],
}

impl Cache {
    pub fn open(root: &Path, budget: u64) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let pack_path = root.join("pack-v1");
        let lock = lock_private_pack_reconciliation_if_current(&pack_path, || true)?;
        let previous = match Mount::packed(&pack_path) {
            Ok(mount) => {
                let reader = Vfs::new(vec![mount.clone()]);
                Some((mount, reader))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            pack_path,
            stage: tempfile::tempdir_in(root)?,
            previous,
            changed: BTreeSet::new(),
            read_bytes: Cell::new(0),
            metadata_budget: budget,
            _lock: lock,
        })
    }

    pub fn product<T>(
        &mut self,
        name: &str,
        body: &str,
        check_layout: impl Fn(&T) -> Option<u64>,
        build: impl FnOnce() -> io::Result<(T, Vec<u8>)>,
    ) -> io::Result<(T, bool)>
    where
        T: DeserializeOwned + Serialize,
    {
        if let Some(descriptor) = self.prepared_product(name, body, &check_layout)? {
            return Ok((descriptor, false));
        }
        let (descriptor, bytes) = build()?;
        self.stage_product(name, body, &descriptor, bytes, check_layout)?;
        Ok((descriptor, true))
    }

    pub fn prepared_product<T: DeserializeOwned>(
        &self,
        name: &str,
        body: &str,
        check_layout: impl Fn(&T) -> Option<u64>,
    ) -> io::Result<Option<T>> {
        let Some(product) = self.receipt::<Product<T>>(name)? else {
            return Ok(None);
        };
        let accepted = check_layout(&product.descriptor) == Some(product.bytes)
            && self.check_body(body, product.bytes, product.digest)?;
        Ok(accepted.then_some(product.descriptor))
    }

    pub fn stage_product<T: Serialize>(
        &mut self,
        name: &str,
        body: &str,
        descriptor: &T,
        bytes: Vec<u8>,
        check_layout: impl Fn(&T) -> Option<u64>,
    ) -> io::Result<()> {
        let fingerprint = ResourceFingerprint::from_bytes(&bytes);
        if check_layout(descriptor) != Some(fingerprint.len) {
            return Err(invalid(format!(
                "{body}: invalid prepared resource byte layout"
            )));
        }
        self.write(body, &bytes)?;
        drop(bytes);
        let product = Product {
            descriptor,
            bytes: fingerprint.len,
            digest: fingerprint.digest,
        };
        self.write_receipt(name, &product)
    }

    fn check_body(&self, body: &str, len: u64, digest: [u8; 32]) -> io::Result<bool> {
        let Some((_, previous)) = &self.previous else {
            return Ok(false);
        };
        let expected = ResourceFingerprint { len, digest };
        let Some(actual) = cache_read(previous.resource_fingerprint(body, 0))? else {
            return Ok(false);
        };
        if actual.fingerprint != expected {
            return Ok(false);
        }
        // Check the backing extent without re-reading an accepted mesh or mip
        // chain. VFS verifies the immutable integrity blocks on range reads.
        Ok(cache_read(previous.resource_len(body))? == Some(len))
    }

    pub fn receipt<T: DeserializeOwned>(&self, name: &str) -> io::Result<Option<T>> {
        let key = receipt_key(name);
        let bytes = if self.changed.contains(&key) {
            Some(fs::read(self.stage.path().join(&key))?)
        } else if let Some((_, previous)) = &self.previous {
            self.read_limited(previous, &key, u64::MAX)?
        } else {
            None
        };
        Ok(bytes.and_then(|bytes| {
            let receipt: Receipt<T> = serde_json::from_slice(&bytes).ok()?;
            (receipt.name == name).then_some(receipt.data)
        }))
    }

    pub fn write_receipt<T: Serialize>(&mut self, name: &str, data: &T) -> io::Result<()> {
        let bytes = serde_json::to_vec(&Receipt {
            name: name.to_owned(),
            data,
        })?;
        if bytes.len() as u64 > self.metadata_budget {
            return Err(invalid(
                "prepared resource receipt exceeds its metadata budget",
            ));
        }
        self.write(&receipt_key(name), &bytes)
    }

    fn write(&mut self, key: &str, bytes: &[u8]) -> io::Result<()> {
        crate::staged_file(self.stage.path(), key)?.write_all(bytes)?;
        self.changed.insert(key.to_owned());
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<(Mount, PublishStats, u64)> {
        let mut predecessor = None;
        if let Some((mount, previous)) = &self.previous {
            predecessor =
                cache_read(previous.resource_fingerprint(MARKER, 0))?.map(|read| read.fingerprint);
            let marker = self.read_limited(previous, MARKER, 256)?;
            if marker.as_deref() == Some(VERSION) && self.changed.is_empty() {
                return Ok((
                    mount.clone(),
                    PublishStats::default(),
                    self.read_bytes.get(),
                ));
            }
        }
        self.write(MARKER, VERSION)?;
        let changed: Vec<_> = self.changed.iter().map(String::as_str).collect();
        let staged = Vfs::new(vec![Mount::loose(self.stage.path())?]);
        let written = repair_private_delta(
            &staged,
            &self.pack_path,
            DeltaPublication {
                marker: MARKER,
                expected_marker: predecessor,
                changed: &changed,
                removed: &[],
                aliases: &[],
                max_written_bytes: u64::MAX,
            },
        )?;
        Ok((
            Mount::packed(&self.pack_path)?,
            written.entries,
            self.read_bytes.get(),
        ))
    }

    fn read_limited(&self, vfs: &Vfs, key: &str, max_bytes: u64) -> io::Result<Option<Vec<u8>>> {
        let Some(read) = cache_read(vfs.resource_fingerprint(key, 0))? else {
            return Ok(None);
        };
        let bytes = read.fingerprint.len;
        if bytes > max_bytes {
            return Ok(None);
        }
        let read_bytes = packed_read_bytes(bytes);
        if read_bytes > self.metadata_budget {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                format!(
                    "resource receipt {key:?} requires {read_bytes} bytes; current metadata grant is {} bytes",
                    self.metadata_budget,
                ),
            ));
        }
        Ok(
            cache_read(vfs.read_range_exact_measured(key, 0..bytes, bytes))?.map(|read| {
                self.read_bytes.set(
                    self.read_bytes
                        .get()
                        .saturating_add(read.payload_bytes_read),
                );
                read.bytes
            }),
        )
    }
}

fn receipt_key(name: &str) -> String {
    format!("native-resources/receipts/{name}.json")
}

fn cache_read<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(data) => Ok(Some(data)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof,
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_delta_keeps_an_old_reader_and_reuses_other_products() {
        let directory = tempfile::tempdir().unwrap();
        let mesh = "native-resources/mesh/a.mesh";
        let image = "native-resources/image/a.rgba8";
        let replacement = "native-resources/image/b.rgba8";
        let mut cache = Cache::open(directory.path(), 1 << 20).unwrap();
        assert_eq!(
            cache
                .product(
                    "geometry/a",
                    mesh,
                    |bytes| Some(*bytes),
                    || Ok((3, vec![1, 2, 3]))
                )
                .unwrap(),
            (3, true),
        );
        cache
            .product(
                "mips/a",
                image,
                |bytes| Some(*bytes),
                || Ok((4, vec![0, 0, 0, 255])),
            )
            .unwrap();
        let old = Vfs::new(vec![cache.finish().unwrap().0]);

        let mut cache = Cache::open(directory.path(), 1 << 20).unwrap();
        assert_eq!(
            cache
                .product::<u64>(
                    "geometry/a",
                    mesh,
                    |bytes| Some(*bytes),
                    || panic!("geometry was rebuilt")
                )
                .unwrap(),
            (3, false),
        );
        assert_eq!(
            cache
                .product(
                    "mips/b",
                    replacement,
                    |bytes| Some(*bytes),
                    || Ok((4, vec![128, 0, 0, 255]))
                )
                .unwrap(),
            (4, true),
        );
        let (next, written, _) = cache.finish().unwrap();
        assert_eq!(written.written_entries, 3); // replaced image, receipt, marker
        let next = Vfs::new(vec![next]);
        assert_eq!(old.read(image).unwrap(), [0, 0, 0, 255]);
        assert_eq!(
            old.resource_len(replacement).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(next.read(replacement).unwrap(), [128, 0, 0, 255]);
        assert_eq!(next.read(mesh).unwrap(), [1, 2, 3]);

        let mut cache = Cache::open(directory.path(), 1 << 20).unwrap();
        cache
            .product::<u64>(
                "mips/b",
                replacement,
                |bytes| Some(*bytes),
                || panic!("image was rebuilt"),
            )
            .unwrap();
        let (_, written, receipt_bytes) = cache.finish().unwrap();
        assert_eq!(written.written_bytes, 0);
        assert!(receipt_bytes > 0);
    }
}
