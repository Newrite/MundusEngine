use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashSet};
use std::marker::PhantomData;
use std::ops::Range;
use std::sync::{Arc, Weak};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::identity::PackageTable;
use crate::{
    DeclaredReference, Error, IdLedger, PackageId, PackedKey, RecordKey, RecordRef, RecordType,
    Registry, Schema, SchemaId, SymbolId,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Put,
    Remove,
}

/// Record declaration read from the package catalog. The package source owns the bodies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Declaration {
    pub key: RecordKey,
    pub schema: SchemaId,
    pub version: u32,
    pub editor_id: Option<String>,
    pub op: Operation,
    pub source: Arc<str>,
    pub references: Vec<DeclaredReference>,
}

/// An active package selected by the profile. A requirement pins one release for v1.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Package {
    pub id: PackageId,
    pub release: u32,
    pub requires: BTreeMap<PackageId, u32>,
    pub before: Vec<PackageId>,
    pub after: Vec<PackageId>,
    pub ledger: IdLedger,
    pub records: Vec<Declaration>,
}

/// Package metadata sufficient to compute the same order used by a Records snapshot.
pub struct PackageOrder<'a> {
    pub id: &'a PackageId,
    pub release: u32,
    pub requires: &'a BTreeMap<PackageId, u32>,
    pub before: &'a [PackageId],
    pub after: &'a [PackageId],
}

impl<'a> From<&'a Package> for PackageOrder<'a> {
    fn from(package: &'a Package) -> Self {
        Self {
            id: &package.id,
            release: package.release,
            requires: &package.requires,
            before: &package.before,
            after: &package.after,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackedReference {
    pub field: u16,
    pub target_schema: SchemaId,
    pub path: Arc<str>,
    pub target: PackedKey,
}

/// A candidate shown by the inspector in application order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub key: PackedKey,
    pub schema: SchemaId,
    pub version: u32,
    pub editor_id: Option<String>,
    pub op: Operation,
    pub provider: SymbolId,
    pub source: Arc<str>,
    pub references: Vec<PackedReference>,
}

pub type Winner = Candidate;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lookup<'a> {
    Found(&'a Winner),
    Removed(&'a Winner),
    Missing,
}

/// An immutable metadata snapshot. Clone shares both metadata and authority.
#[derive(Clone, Debug)]
pub struct Snapshot(Arc<SnapshotData>);

#[derive(Debug)]
struct SnapshotData {
    packages: PackageTable,
    schemas: Box<[Arc<Schema>]>,
    load_order: Vec<SymbolId>,
    releases: Vec<u32>,
    candidates: Vec<Candidate>,
    chains: Vec<Chain>,
}

#[derive(Debug)]
struct Chain {
    key: PackedKey,
    candidates: Range<usize>,
}

/// A consumer-local address. It carries no body or residency right.
#[derive(Debug)]
pub struct RecordHandle<T> {
    snapshot: Weak<SnapshotData>,
    key: PackedKey,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for RecordHandle<T> {
    fn clone(&self) -> Self {
        Self {
            snapshot: self.snapshot.clone(),
            key: self.key,
            marker: PhantomData,
        }
    }
}

impl Snapshot {
    pub fn resolve<'a>(
        packages: impl IntoIterator<Item = &'a Package>,
        registry: &Registry,
    ) -> Result<Self, Error> {
        let packages: Vec<_> = packages.into_iter().collect();
        let mut table = PackageTable::default();
        let mut by_name = packages.clone();
        by_name.sort_unstable_by(|a, b| a.id.cmp(&b.id));

        for package in &by_name {
            table.insert(&package.id)?;
            if package.release == 0 {
                return Err(Error::new(format!(
                    "package {} has a zero release",
                    package.id
                )));
            }
            package
                .ledger
                .validate()
                .map_err(|error| Error::new(format!("package {} ledger: {error}", package.id)))?;
        }
        let order = order_packages(
            &packages
                .iter()
                .copied()
                .map(PackageOrder::from)
                .collect::<Vec<_>>(),
        )?;
        let mut snapshot = SnapshotData {
            packages: table,
            schemas: registry.shared_descriptors().cloned().collect(),
            load_order: Vec::with_capacity(order.len()),
            releases: by_name.iter().map(|package| package.release).collect(),
            candidates: Vec::with_capacity(
                packages.iter().map(|package| package.records.len()).sum(),
            ),
            chains: Vec::new(),
        };
        for index in order {
            snapshot.add_package(packages[index], registry)?;
        }
        snapshot.index_chains()?;
        snapshot.validate_targets()?;
        Ok(Self(Arc::new(snapshot)))
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = &Winner> {
        self.0.entries()
    }

    pub fn chain(&self, key: PackedKey) -> Option<&[Candidate]> {
        let index = self
            .0
            .chains
            .binary_search_by_key(&key, |chain| chain.key)
            .ok()?;
        Some(&self.0.candidates[self.0.chains[index].candidates.clone()])
    }

    /// Look up an authored name in the catalog, including shadowed and removed versions.
    pub fn records_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = RecordKey> + 'a {
        self.0.chains.iter().filter_map(move |chain| {
            self.0.candidates[chain.candidates.clone()]
                .iter()
                .any(|candidate| {
                    candidate
                        .editor_id
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(name))
                })
                .then(|| self.key(chain.key).expect("accepted record key"))
        })
    }

    pub(crate) fn validate_candidate(
        &self,
        key: &RecordKey,
        provider: &PackageId,
    ) -> Result<(), Error> {
        let candidate = self
            .packed_key(key)
            .and_then(|key| self.chain(key))
            .and_then(|chain| {
                let provider = self.package_symbol(provider)?;
                chain
                    .iter()
                    .find(|candidate| candidate.provider == provider)
            })
            .ok_or_else(|| Error::new(format!("{provider} has no operation for {key}")))?;
        self.0.validate_candidate_targets(candidate)
    }

    pub fn package(&self, symbol: SymbolId) -> Option<&PackageId> {
        self.0.packages.package(symbol)
    }

    pub(crate) fn package_symbol(&self, id: &PackageId) -> Option<SymbolId> {
        self.0.packages.symbol(id)
    }

    pub(crate) fn schema_at(&self, slot: u32) -> &Schema {
        &self.0.schemas[slot as usize]
    }

    pub(crate) fn schema_slot(&self, id: &SchemaId) -> Option<u32> {
        let index = self
            .0
            .schemas
            .binary_search_by(|schema| schema.id.cmp(id))
            .ok()?;
        u32::try_from(index).ok()
    }

    pub fn package_release(&self, provider: SymbolId) -> Option<u32> {
        self.0.releases.get(provider.get() as usize).copied()
    }

    pub(crate) fn release_of(&self, id: &PackageId) -> Option<u32> {
        self.package_release(self.0.packages.symbol(id)?)
    }

    pub fn load_order(&self) -> &[SymbolId] {
        &self.0.load_order
    }

    pub fn packed_key(&self, key: &RecordKey) -> Option<PackedKey> {
        self.0.packages.pack(key)
    }

    pub fn key(&self, key: PackedKey) -> Option<RecordKey> {
        self.0.packages.unpack(key)
    }

    pub fn outcome(&self, key: &RecordKey) -> Lookup<'_> {
        self.packed_key(key)
            .map_or(Lookup::Missing, |key| self.outcome_packed(key))
    }

    pub fn outcome_packed(&self, key: PackedKey) -> Lookup<'_> {
        match self.0.winner(key) {
            Some(winner) if winner.op == Operation::Put => Lookup::Found(winner),
            Some(winner) => Lookup::Removed(winner),
            None => Lookup::Missing,
        }
    }

    pub fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn bind<T: RecordType>(&self, link: &RecordRef<T>) -> Result<RecordHandle<T>, Error> {
        let key = link.key();
        match self.outcome(key) {
            Lookup::Found(winner)
                if winner.schema.as_str() == T::SCHEMA && winner.version == T::VERSION =>
            {
                let slot = self
                    .schema_slot(&winner.schema)
                    .expect("accepted winner has a descriptor");
                self.schema_at(slot).check_binding_owner::<T>()?;
                Ok(RecordHandle {
                    snapshot: Arc::downgrade(&self.0),
                    key: winner.key,
                    marker: PhantomData,
                })
            }
            Lookup::Found(winner) => Err(Error::new(format!(
                "{key} has schema {} v{}, expected {} v{}",
                winner.schema,
                winner.version,
                T::SCHEMA,
                T::VERSION
            ))),
            Lookup::Removed(_) => Err(Error::new(format!("{key} was removed"))),
            Lookup::Missing => Err(Error::new(format!("{key} is missing"))),
        }
    }

    pub fn get<T: RecordType>(&self, handle: &RecordHandle<T>) -> Option<&Winner> {
        if handle.snapshot.as_ptr() != Arc::as_ptr(&self.0) {
            return None;
        }
        self.0.winner(handle.key)
    }

    /// Validate an owned authoring document against this generation's winner and links.
    pub fn validate_body(
        &self,
        winner: &Winner,
        body: &Value,
        registry: &Registry,
    ) -> Result<(), Error> {
        if !matches!(self.outcome_packed(winner.key), Lookup::Found(current) if std::ptr::eq(winner, current))
        {
            return Err(Error::new(
                "body requires a live winner from the accepted catalog",
            ));
        }
        let references = registry
            .references(winner.schema.as_str(), winner.version, body)
            .map_err(|error| self.0.winner_error(winner, error))?;
        let matches = references.len() == winner.references.len()
            && references
                .iter()
                .zip(&winner.references)
                .all(|(from_body, from_catalog)| {
                    from_body.field == from_catalog.field
                        && from_body.path == from_catalog.path
                        && from_body.target_schema == from_catalog.target_schema
                        && self.packed_key(&from_body.target) == Some(from_catalog.target)
                });
        if !matches {
            return Err(self
                .0
                .winner_error(winner, "body references do not match the catalog"));
        }
        Ok(())
    }
}

impl SnapshotData {
    fn entries(&self) -> impl ExactSizeIterator<Item = &Winner> {
        self.chains
            .iter()
            .map(|chain| &self.candidates[chain.candidates.end - 1])
    }

    fn winner(&self, key: PackedKey) -> Option<&Winner> {
        let index = self
            .chains
            .binary_search_by_key(&key, |chain| chain.key)
            .ok()?;
        Some(&self.candidates[self.chains[index].candidates.end - 1])
    }

    fn add_package(&mut self, package: &Package, registry: &Registry) -> Result<(), Error> {
        let provider = self
            .packages
            .symbol(&package.id)
            .expect("active package was indexed");
        self.load_order.push(provider);
        let mut records = HashSet::new();
        for record in &package.records {
            let result = self.add_record(package, provider, record, registry, &mut records);
            result.map_err(|error| {
                Error::new(format!(
                    "{} release {} at {} for {}: {error}",
                    package.id, package.release, record.source, record.key
                ))
            })?;
        }
        Ok(())
    }

    fn add_record(
        &mut self,
        package: &Package,
        provider: SymbolId,
        record: &Declaration,
        registry: &Registry,
        records: &mut HashSet<PackedKey>,
    ) -> Result<(), Error> {
        let (schema_id, _) = registry.require(record.schema.as_str(), record.version)?;
        require_visible(package, record.key.origin())?;
        let key = self
            .packages
            .pack(&record.key)
            .ok_or_else(|| Error::new("record origin is outside the profile"))?;
        if !records.insert(key) {
            return Err(Error::new("duplicate record declaration in one package"));
        }
        if key.package == provider {
            if record.op == Operation::Remove {
                return Err(Error::new(
                    "an origin must issue a definition before it can be removed",
                ));
            }
            package.ledger.validate_live(key.local)?;
        }
        let references = self.pack_references(package, record)?;
        self.candidates.push(Candidate {
            key,
            schema: schema_id.clone(),
            version: record.version,
            editor_id: record.editor_id.clone(),
            op: record.op,
            provider,
            source: record.source.clone(),
            references,
        });
        Ok(())
    }

    fn index_chains(&mut self) -> Result<(), Error> {
        let mut rank = vec![0; self.load_order.len()];
        for (index, provider) in self.load_order.iter().enumerate() {
            rank[provider.get() as usize] = index;
        }
        self.candidates
            .sort_unstable_by_key(|entry| (entry.key, rank[entry.provider.get() as usize]));
        let mut start = 0;
        for group in self.candidates.chunk_by(|a, b| a.key == b.key) {
            let original = &group[0];
            if original.key.package != original.provider {
                return Err(
                    self.winner_error(original, "override has no definition in its origin package")
                );
            }
            for entry in &group[1..] {
                if original.schema != entry.schema || original.version != entry.version {
                    return Err(self.winner_error(
                        entry,
                        format!(
                            "override changes the schema from {} v{} to {} v{}",
                            original.schema, original.version, entry.schema, entry.version
                        ),
                    ));
                }
            }
            let end = start + group.len();
            self.chains.push(Chain {
                key: original.key,
                candidates: start..end,
            });
            start = end;
        }
        Ok(())
    }

    fn pack_references(
        &self,
        package: &Package,
        record: &Declaration,
    ) -> Result<Vec<PackedReference>, Error> {
        if record.op == Operation::Remove {
            if record.references.is_empty() {
                return Ok(Vec::new());
            }
            return Err(Error::new("removed record declares body references"));
        }
        record
            .references
            .iter()
            .map(|reference| {
                require_visible(package, reference.target.origin())?;
                let target = self.packages.pack(&reference.target).ok_or_else(|| {
                    Error::new(format!(
                        "field {} target {} is outside the profile",
                        reference.path, reference.target
                    ))
                })?;
                Ok(PackedReference {
                    field: reference.field,
                    target_schema: reference.target_schema.clone(),
                    path: reference.path.clone(),
                    target,
                })
            })
            .collect()
    }

    fn validate_targets(&self) -> Result<(), Error> {
        for entry in self.entries() {
            self.validate_candidate_targets(entry)?;
        }
        Ok(())
    }

    fn validate_candidate_targets(&self, entry: &Candidate) -> Result<(), Error> {
        for edge in &entry.references {
            let target_key = || {
                self.packages
                    .unpack(edge.target)
                    .expect("reference package was checked")
            };
            let target = self.winner(edge.target).ok_or_else(|| {
                self.winner_error(
                    entry,
                    format!("field {} targets missing {}", edge.path, target_key()),
                )
            })?;
            if target.op != Operation::Put {
                return Err(self.winner_error(
                    entry,
                    format!("field {} targets removed {}", edge.path, target_key()),
                ));
            }
            if edge.target_schema != target.schema {
                return Err(self.winner_error(
                    entry,
                    format!(
                        "field {} targets {} with incompatible schema {}",
                        edge.path,
                        target_key(),
                        target.schema
                    ),
                ));
            }
        }
        Ok(())
    }

    fn winner_error(&self, winner: &Winner, description: impl std::fmt::Display) -> Error {
        let provider = self
            .packages
            .package(winner.provider)
            .expect("winner provider was indexed");
        let key = self
            .packages
            .unpack(winner.key)
            .expect("winner key was indexed");
        let release = self.releases[winner.provider.get() as usize];
        Error::new(format!(
            "{provider} release {release} at {} for {key}: {description}",
            winner.source
        ))
    }
}

fn require_visible(package: &Package, target: &PackageId) -> Result<(), Error> {
    if *target == package.id || package.requires.contains_key(target) {
        Ok(())
    } else {
        Err(Error::new(format!(
            "target origin {target} requires a direct dependency"
        )))
    }
}

/// Resolve profile positions in application order, with the highest priority last.
pub fn order_packages(packages: &[PackageOrder<'_>]) -> Result<Vec<usize>, Error> {
    let mut indices = BTreeMap::new();
    for (index, package) in packages.iter().enumerate() {
        if indices.insert(package.id, index).is_some() {
            return Err(Error::new(format!(
                "duplicate package identity {}",
                package.id
            )));
        }
    }
    let mut exits = vec![BTreeSet::new(); packages.len()];
    let mut incoming = vec![0; packages.len()];
    let mut edge = |from: usize, to: usize| {
        if exits[from].insert(to) {
            incoming[to] += 1;
        }
    };
    for (index, package) in packages.iter().enumerate() {
        for (requirement, &release) in package.requires {
            let &dependency = indices.get(requirement).ok_or_else(|| {
                Error::new(format!(
                    "package {} requires missing package {requirement}",
                    package.id
                ))
            })?;
            if packages[dependency].release != release {
                return Err(Error::new(format!(
                    "package {} requires {requirement} release {release}, but release {} is active",
                    package.id, packages[dependency].release
                )));
            }
            edge(dependency, index);
        }
        for target in package.before {
            if let Some(&next) = indices.get(target) {
                edge(index, next);
            }
        }
        for target in package.after {
            if let Some(&previous) = indices.get(target) {
                edge(previous, index);
            }
        }
    }

    let mut available: BinaryHeap<_> = incoming
        .iter()
        .enumerate()
        .filter_map(|(i, &count)| (count == 0).then_some(Reverse(i)))
        .collect();
    let mut order = Vec::with_capacity(packages.len());
    while let Some(Reverse(index)) = available.pop() {
        order.push(index);
        for &next in &exits[index] {
            incoming[next] -= 1;
            if incoming[next] == 0 {
                available.push(Reverse(next));
            }
        }
    }
    if order.len() == packages.len() {
        return Ok(order);
    }
    Err(dependency_cycle(packages, &exits, &incoming))
}

fn dependency_cycle(
    packages: &[PackageOrder<'_>],
    exits: &[BTreeSet<usize>],
    incoming: &[usize],
) -> Error {
    // Every remaining node has a remaining predecessor. Walk those predecessors
    // until a node repeats, isolating the cycle from its downstream consumers.
    let mut predecessor = vec![None; packages.len()];
    for (from, targets) in exits.iter().enumerate().filter(|(i, _)| incoming[*i] > 0) {
        for &to in targets.iter().filter(|&&i| incoming[i] > 0) {
            predecessor[to] = Some(from);
        }
    }
    let start = incoming
        .iter()
        .position(|&n| n > 0)
        .expect("cyclic graph has nodes");
    let mut position = BTreeMap::new();
    let mut path = Vec::new();
    let mut current = start;
    while !position.contains_key(&current) {
        position.insert(current, path.len());
        path.push(current);
        current = predecessor[current].expect("remaining node has a predecessor");
    }
    path.push(current);
    let cycle = path[position[&current]..]
        .iter()
        .rev()
        .map(|&index| packages[index].id.as_str())
        .collect::<Vec<_>>()
        .join(" -> ");
    Error::new(format!("package dependency cycle: {cycle}"))
}
