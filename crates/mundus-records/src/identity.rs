use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::Error;

pub(crate) fn intern_name(name: &mut Arc<str>, names: &mut BTreeSet<Arc<str>>) {
    if let Some(existing) = names.get(name.as_ref()) {
        *name = Arc::clone(existing);
    } else {
        names.insert(Arc::clone(name));
    }
}

// These identifiers are wire names. VFS paths and display names use their own rules.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|segment| {
            let bytes = segment.as_bytes();
            bytes.first().is_some_and(u8::is_ascii_lowercase)
                && segment.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                })
        })
}

macro_rules! namespaced_id {
    ($name:ident, $description:literal) => {
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(Arc<str>);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub(crate) fn interned(&mut self, names: &mut BTreeSet<Arc<str>>) {
                intern_name(&mut self.0, names);
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(name: &str) -> Result<Self, Error> {
                if valid_name(name) {
                    Ok(Self(Arc::from(name)))
                } else {
                    Err(Error::new(format!(
                        concat!("invalid ", $description, " {:?}"),
                        name
                    )))
                }
            }
        }

        impl_string_wire!($name);
    };
}

macro_rules! impl_string_wire {
    ($name:ident) => {
        impl fmt::Display for $name {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.write(out)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    };
}

namespaced_id!(PackageId, "package ID");
namespaced_id!(SchemaId, "schema ID");

impl PackageId {
    fn write(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.as_str())
    }
}

impl SchemaId {
    fn write(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.as_str())
    }
}

/// Number issued by the origin package, shared by all types in that package.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LocalId(NonZeroU32);

impl LocalId {
    pub fn new(value: u32) -> Option<Self> {
        NonZeroU32::new(value).map(Self)
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }

    fn write(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "0x{:x}", self.get())
    }
}

impl FromStr for LocalId {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Error> {
        let id = value.strip_prefix("0x").and_then(|digits| {
            if digits.starts_with('0')
                || !digits
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            {
                return None;
            }
            Self::new(u32::from_str_radix(digits, 16).ok()?)
        });
        id.ok_or_else(|| Error::new(format!("invalid nonzero u32 local ID {value:?}")))
    }
}

impl_string_wire!(LocalId);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct RecordKey {
    origin: PackageId,
    local: LocalId,
}

impl RecordKey {
    pub fn new(origin: PackageId, local: LocalId) -> Self {
        Self { origin, local }
    }

    pub fn origin(&self) -> &PackageId {
        &self.origin
    }

    pub fn local(&self) -> LocalId {
        self.local
    }

    fn write(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}:{}", self.origin, self.local)
    }
}

impl FromStr for RecordKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let (origin, local) = s
            .split_once(':')
            .ok_or_else(|| Error::new(format!("invalid record key {s:?}")))?;
        Ok(Self::new(origin.parse()?, local.parse()?))
    }
}

impl_string_wire!(RecordKey);

/// Persistent identity exported by a package's bulk placement section.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PlacementKey(RecordKey);

impl PlacementKey {
    pub fn new(origin: PackageId, local: LocalId) -> Self {
        Self(RecordKey::new(origin, local))
    }

    pub fn origin(&self) -> &PackageId {
        self.0.origin()
    }

    pub fn local(&self) -> LocalId {
        self.0.local()
    }

    /// The common allocation identity, for cross-section collision checks.
    pub fn as_record_key(&self) -> &RecordKey {
        &self.0
    }

    fn write(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.write(out)
    }
}

impl FromStr for PlacementKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        s.parse::<RecordKey>().map(Self)
    }
}

impl_string_wire!(PlacementKey);

macro_rules! spatial_key {
    ($name:ident) => {
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(RecordKey);

        impl $name {
            pub fn new(origin: PackageId, local: LocalId) -> Self {
                Self(RecordKey::new(origin, local))
            }

            pub fn origin(&self) -> &PackageId {
                self.0.origin()
            }

            pub fn local(&self) -> LocalId {
                self.0.local()
            }

            pub fn as_record_key(&self) -> &RecordKey {
                &self.0
            }

            fn write(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.write(out)
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(s: &str) -> Result<Self, Error> {
                s.parse::<RecordKey>().map(Self)
            }
        }

        impl From<RecordKey> for $name {
            fn from(value: RecordKey) -> Self {
                Self(value)
            }
        }

        impl_string_wire!($name);
    };
}

spatial_key!(WorldKey);
spatial_key!(SpaceKey);
spatial_key!(SpaceEnvironmentKey);
spatial_key!(PortalKey);
spatial_key!(TerrainKey);
spatial_key!(TerrainLayerKey);

/// Persistent part of a package manifest. IDs below the high-water mark are
/// reserved, even if they have no live record.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IdLedger {
    next: LocalId,
    #[serde(default, skip_serializing_if = "is_false")]
    exhausted: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    retired: BTreeSet<LocalId>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for IdLedger {
    fn default() -> Self {
        Self {
            next: LocalId(NonZeroU32::MIN),
            exhausted: false,
            retired: BTreeSet::new(),
        }
    }
}

impl IdLedger {
    pub fn next(&self) -> LocalId {
        self.next
    }

    pub fn exhausted(&self) -> bool {
        self.exhausted
    }

    pub fn retired(&self) -> &BTreeSet<LocalId> {
        &self.retired
    }

    pub fn from_parts(
        next: LocalId,
        exhausted: bool,
        retired: BTreeSet<LocalId>,
    ) -> Result<Self, Error> {
        let ledger = Self {
            next,
            exhausted,
            retired,
        };
        ledger.validate()?;
        Ok(ledger)
    }

    pub fn allocate(&mut self) -> Result<LocalId, Error> {
        self.validate()?;
        if self.exhausted {
            return Err(Error::new("local ID space exhausted"));
        }
        let id = self.next;
        if let Some(next) = id.get().checked_add(1).and_then(LocalId::new) {
            self.next = next;
        } else {
            self.exhausted = true;
        }
        Ok(id)
    }

    pub fn retire(&mut self, id: LocalId) -> Result<(), Error> {
        self.validate_live(id)?;
        self.retired.insert(id);
        Ok(())
    }

    pub fn is_retired(&self, id: LocalId) -> bool {
        self.retired.contains(&id)
    }

    /// Validate the monotonic portion of an authoring publication. The package
    /// editor also checks the previous and proposed record sets.
    pub fn check_successor(&self, next: &Self) -> Result<(), Error> {
        self.validate()?;
        next.validate()?;
        if next.next < self.next || (self.exhausted && !next.exhausted) {
            return Err(Error::new(
                "local ID allocation high-water mark went backwards",
            ));
        }
        if let Some(id) = self.retired.difference(&next.retired).next() {
            return Err(Error::new(format!("local ID {id} must remain retired")));
        }
        Ok(())
    }

    pub fn validate_live(&self, id: LocalId) -> Result<(), Error> {
        if !self.exhausted && id >= self.next {
            return Err(Error::new(format!("local ID {id} has not been issued")));
        }
        if self.is_retired(id) {
            return Err(Error::new(format!("local ID {id} was retired")));
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.exhausted && self.next.get() != u32::MAX {
            return Err(Error::new("exhausted ledger must record the last local ID"));
        }
        if let Some(id) = self.retired.last()
            && !self.exhausted
            && *id >= self.next
        {
            return Err(Error::new(format!(
                "retired local ID {id} has not been issued"
            )));
        }
        Ok(())
    }
}

/// Table-local symbol. The table owner defines its scope and lifetime.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SymbolId(u32);

impl SymbolId {
    pub const fn new(index: u32) -> Self {
        Self(index)
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PackedKey {
    pub package: SymbolId,
    pub local: LocalId,
}

#[derive(Debug, Default)]
pub(crate) struct PackageTable {
    names: Vec<PackageId>,
    indices: HashMap<PackageId, SymbolId>,
}

impl PackageTable {
    pub(crate) fn insert(&mut self, package: &PackageId) -> Result<SymbolId, Error> {
        let index =
            u32::try_from(self.names.len()).map_err(|_| Error::new("package table overflow"))?;
        let id = SymbolId(index);
        if self.indices.contains_key(package) {
            return Err(Error::new(format!("duplicate active package {package}")));
        }
        self.indices.insert(package.clone(), id);
        self.names.push(package.clone());
        Ok(id)
    }

    pub(crate) fn symbol(&self, package: &PackageId) -> Option<SymbolId> {
        self.indices.get(package).copied()
    }

    pub(crate) fn package(&self, symbol: SymbolId) -> Option<&PackageId> {
        self.names.get(symbol.get() as usize)
    }

    pub(crate) fn pack(&self, key: &RecordKey) -> Option<PackedKey> {
        Some(PackedKey {
            package: self.symbol(key.origin())?,
            local: key.local(),
        })
    }

    pub(crate) fn unpack(&self, key: PackedKey) -> Option<RecordKey> {
        Some(RecordKey::new(
            self.package(key.package)?.clone(),
            key.local,
        ))
    }
}
