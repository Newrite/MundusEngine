//! Editor ownership of staged HLOD work from current effective pages.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, IoTaskPool, Task, block_on, poll_once};
use mundus_cook::hlod::forest_packets::ForestPacketPolicy;
use mundus_cook::hlod::{self, HlodCookReceipt, HlodCookRecipe, PreparedHlodCook};
use mundus_vfs::{PublicationGuard, Vfs};
use mundus_world::hlod::HlodRequest;
#[cfg(test)]
use mundus_world::hlod::service::HlodPublished;
use mundus_world::hlod::service::{HlodProductTarget, HlodPublicationGrant};
use mundus_world::{PlacementPages, ResolvedPlacements, WorldEditor, WorldError};

mod forest;
mod source;
#[cfg(test)]
mod tests;

enum Worker {
    Source(Task<Result<AcceptedSource, RebuildError>>),
    Cook(Task<Result<PreparedHlodCook, RebuildError>>),
    Publish(Task<Result<HlodCookReceipt, RebuildError>>),
}

enum RebuildError {
    Conflict,
    Unavailable(String),
}

impl From<WorldError> for RebuildError {
    fn from(error: WorldError) -> Self {
        if error.is_publication_conflict() {
            Self::Conflict
        } else {
            Self::Unavailable(error.to_string())
        }
    }
}

impl From<String> for RebuildError {
    fn from(error: String) -> Self {
        Self::Unavailable(error)
    }
}

impl From<&str> for RebuildError {
    fn from(error: &str) -> Self {
        Self::Unavailable(error.into())
    }
}

enum Completed {
    Source(AcceptedSource),
    Cook(PreparedHlodCook),
    Publish(HlodCookReceipt),
}

struct AcceptedSource {
    resolved: ResolvedPlacements,
    proof: Arc<source::Verified>,
    forest: Option<forest::Changes>,
}

impl Worker {
    fn poll(&mut self) -> Option<Result<Completed, RebuildError>> {
        match self {
            Self::Source(task) => {
                block_on(poll_once(task)).map(|result| result.map(Completed::Source))
            }
            Self::Cook(task) => block_on(poll_once(task)).map(|result| result.map(Completed::Cook)),
            Self::Publish(task) => {
                block_on(poll_once(task)).map(|result| result.map(Completed::Publish))
            }
        }
    }
}

pub(super) struct Rebuild {
    recipe: Option<Arc<HlodCookRecipe>>,
    native_world: Option<Arc<mundus_world::NativeWorld>>,
    forest: Option<forest::Rebuild>,
    target: HlodProductTarget,
    output: PathBuf,
    request: Option<HlodRequest>,
    pages: Option<Arc<PlacementPages>>,
    issued: bool,
    worker: Option<(HlodRequest, Worker)>,
    sequence: Arc<AtomicU64>,
    source: Option<source::Source>,
    verified: Option<Arc<source::Verified>>,
    source_issued: bool,
    source_invalidated: bool,
    next_source_file: usize,
    #[cfg(test)]
    published: Option<HlodPublished>,
    status: String,
}

pub(crate) struct RegionalCanopySource<'a> {
    pub(crate) pages: &'a Arc<PlacementPages>,
    pub(crate) policy: &'a Arc<ForestPacketPolicy>,
    pub(crate) output: &'a Path,
    pub(crate) grant: HlodPublicationGrant,
    pub(crate) request: HlodRequest,
    pub(crate) sequence: &'a Arc<AtomicU64>,
    pub(crate) catalogue_revision: u64,
    pub(crate) catalogue_rebuilding: bool,
}

impl Drop for Rebuild {
    fn drop(&mut self) {
        self.sequence.store(0, Ordering::Release);
    }
}

impl Rebuild {
    pub(super) fn new(
        recipe: Option<HlodCookRecipe>,
        forest: Option<(ForestPacketPolicy, PathBuf)>,
        target: HlodProductTarget,
        output: PathBuf,
        revision: u64,
    ) -> Self {
        Self {
            recipe: recipe.map(Arc::new),
            native_world: None,
            forest: forest.map(|(policy, store)| forest::Rebuild::new(policy, store)),
            target,
            output,
            request: Some(HlodRequest {
                source_generation: revision,
                sequence: 1,
            }),
            pages: None,
            issued: false,
            worker: None,
            sequence: Arc::new(AtomicU64::new(1)),
            source: None,
            verified: None,
            source_issued: false,
            source_invalidated: false,
            next_source_file: 0,
            #[cfg(test)]
            published: None,
            status: "HLOD is awaiting current effective placement pages".into(),
        }
    }

    pub(super) fn space(&self) -> &str {
        &self.target.space
    }

    pub(super) fn current_canopy(&self, world: &WorldEditor) -> Option<RegionalCanopySource<'_>> {
        let request = self.request?;
        if request.source_generation != world.scene_revision(self.space())
            || world.scene(self.space()).is_none()
        {
            return None;
        }
        let pages = self.pages.as_ref()?;
        let forest = self.forest.as_ref()?;
        let (policy, output, grant) =
            forest.canopy_store(self.verified.as_ref()?.forest_tiers.as_deref()?);
        Some(RegionalCanopySource {
            pages,
            policy,
            output,
            grant,
            request,
            sequence: &self.sequence,
            catalogue_revision: forest.canopy_revision(),
            catalogue_rebuilding: forest.canopy_rebuilding(),
        })
    }

    pub(super) fn request_visual_forest_roots(
        &mut self,
        roots: impl IntoIterator<Item = mundus_world::hlod::HlodNode>,
    ) {
        if let Some(forest) = &mut self.forest {
            forest.request_visual_roots(roots);
        }
    }

    pub(super) fn configure_forest_source(&self, stream: &mut crate::stream::Stream) {
        if let Some(forest) = &self.forest {
            forest.configure_forest_source(self.space(), stream);
        }
    }

    pub(super) fn with_current_visual_forest<T>(
        &self,
        world: &WorldEditor,
        room: Entity,
        visit: impl FnOnce(
            &[mundus_world::hlod::HlodNode],
            crate::forest_tier_startup::CurrentForestTiers<'_>,
            &Arc<AtomicU64>,
        ) -> T,
    ) -> Option<T> {
        let source = self.current_canopy(world)?;
        let (roots, tiers) = self.forest.as_ref()?.current_visual(
            source.request,
            source.pages,
            source.sequence,
            room,
        )?;
        Some(visit(roots, tiers, source.sequence))
    }

    pub(super) fn status(&self) -> &str {
        if self.recipe.is_none()
            && self.pages.is_some()
            && let Some(forest) = &self.forest
        {
            return forest.status();
        }
        &self.status
    }

    pub(super) fn forest_status(&self) -> Option<&str> {
        self.recipe.as_ref()?;
        Some(self.forest.as_ref()?.status())
    }

    #[cfg(test)]
    pub(super) fn request(&self) -> HlodRequest {
        self.request.expect("live test request")
    }

    pub(super) fn attach_base(
        &mut self,
        pack: &Path,
        root: &Path,
        loose: Arc<Vfs>,
        scene_key: &str,
    ) -> Result<(), String> {
        let grant = self
            .recipe
            .as_ref()
            .and_then(|recipe| recipe.editor_source_grant())
            .or_else(|| self.forest.as_ref().and_then(forest::Rebuild::source_grant))
            .ok_or("the HLOD recipe requires limits.editor_source to verify an editor baseline")?;
        self.source = Some(source::Source::new(
            pack,
            root,
            loose,
            scene_key,
            &self.output,
            grant,
            self.forest.is_some(),
        )?);
        Ok(())
    }

    /// The effective source owner must already have proved the current editor
    /// records, and both the terrain and assets that belong to this request.
    fn accept_source(
        &mut self,
        request: HlodRequest,
        pages: Arc<PlacementPages>,
        world: &WorldEditor,
    ) -> bool {
        let (assets, index) = pages.source();
        if self.request != Some(request)
            || request.source_generation != world.scene_revision(self.space())
            || world.scene(self.space()).is_none()
            || pages.space().id != self.target.space
            || index.id != self.target.world
            || !assets.is_packed_snapshot()
            || self
                .pages
                .as_ref()
                .is_some_and(|current| !Arc::ptr_eq(current, &pages))
        {
            return false;
        }
        self.pages = Some(pages);
        true
    }

    pub(super) fn invalidate(&mut self, revision: u64) {
        self.request = self.request.and_then(|old| {
            Some(HlodRequest {
                source_generation: revision,
                sequence: old.sequence.checked_add(1)?,
            })
        });
        self.sequence.store(
            self.request.map_or(0, |request| request.sequence),
            Ordering::Release,
        );
        self.pages = None;
        self.issued = false;
        self.source_issued = false;
        if let Some(forest) = &mut self.forest {
            forest.invalidate();
        }
        #[cfg(test)]
        {
            self.published = None;
        }
        self.status = if self.source_invalidated {
            "Editor source changed. Reopen with a current ordinary cooked baseline".into()
        } else if self.request.is_some() {
            "HLOD is awaiting current effective placement pages".into()
        } else {
            "HLOD request sequence exhausted".into()
        };
    }

    pub(super) fn set_world(
        &mut self,
        next: &Arc<mundus_world::NativeWorld>,
        editor: &WorldEditor,
    ) {
        let previous = self.native_world.as_ref().unwrap_or(editor.index());
        if Arc::ptr_eq(previous, next) {
            return;
        }
        let changed = previous.catalog().changed_base_slots(next.catalog());
        let uses_changed = |id: &str| {
            next.base_slot(id)
                .is_some_and(|slot| changed.contains(&slot))
        };
        let affected = !changed.is_empty()
            && if let Some(pages) = &self.pages {
                pages
                    .pages()
                    .iter()
                    .any(|page| page.bases.iter().any(|base| uses_changed(base)))
            } else {
                editor.scene(self.space()).is_none_or(|scene| {
                    scene
                        .placements
                        .iter()
                        .any(|placement| uses_changed(&placement.base))
                })
            };
        self.native_world = Some(next.clone());
        if affected {
            self.invalidate(editor.scene_revision(self.space()));
        }
    }

    #[cfg(test)]
    pub(super) fn published(&self, world: &WorldEditor) -> Option<&HlodPublished> {
        if world.scene(self.space()).is_none()
            || self.request?.source_generation != world.scene_revision(self.space())
            || self.verified.as_ref().is_some_and(|proof| !proof.current())
        {
            return None;
        }
        self.published.as_ref()
    }

    pub(super) fn poll(&mut self, world: &WorldEditor) {
        let revision = world.scene_revision(self.space());
        let resident = world.scene(self.space()).is_some();
        if self
            .request
            .is_some_and(|request| request.source_generation != revision)
            || ((self.pages.is_some() || self.source_issued) && !resident)
        {
            self.invalidate(revision);
        }
        if let Some(proof) = &self.verified {
            let observed = match proof.file_current(self.next_source_file) {
                Some(observed) => {
                    self.next_source_file += 1;
                    observed
                }
                None => {
                    self.next_source_file = 1;
                    proof.file_current(0).unwrap_or(false)
                }
            };
            if !observed {
                self.source_invalidated = true;
                self.verified = None;
                self.invalidate(revision);
            }
        }
        if let Some(forest) = &mut self.forest
            && !forest.poll(
                self.request,
                self.pages.as_ref(),
                self.verified.as_ref(),
                &self.sequence,
            )
        {
            self.source_invalidated = true;
            self.verified = None;
            self.invalidate(revision);
            return;
        }
        if let Some((issued, worker)) = &mut self.worker {
            let Some(result) = worker.poll() else {
                return;
            };
            let issued = *issued;
            self.worker = None;
            if self.request == Some(issued) && issued.source_generation == revision && resident {
                let current = match &result {
                    Ok(Completed::Source(source)) => source.proof.current(),
                    _ => self.verified.as_ref().is_none_or(|proof| proof.current()),
                };
                if !current {
                    self.source_invalidated = true;
                    self.verified = None;
                    self.invalidate(revision);
                    return;
                }
                match result {
                    Ok(Completed::Source(AcceptedSource {
                        resolved,
                        proof,
                        forest: changes,
                    })) => {
                        if self.accept_source(issued, resolved.pages, world) {
                            info!(
                                space = %self.target.space,
                                request = ?issued,
                                authority = ?resolved.authority,
                                reads = ?resolved.reads,
                                writes = ?resolved.publication,
                                "editor accepted current effective HLOD placement pages"
                            );
                            if let (Some(forest), Some(pages), Some(changes)) =
                                (&mut self.forest, &self.pages, changes)
                            {
                                forest.accept_source(
                                    pages.clone(),
                                    resolved.authority,
                                    changes,
                                    &proof,
                                );
                            }
                            self.verified = Some(proof);
                            self.next_source_file = 0;
                        }
                    }
                    Ok(Completed::Cook(work)) if self.pages.is_some() => {
                        self.start_publish(issued, work);
                    }
                    Ok(Completed::Publish(receipt)) if self.pages.is_some() => {
                        self.accept_publication(issued, receipt);
                    }
                    Ok(Completed::Cook(_) | Completed::Publish(_)) => {}
                    Err(RebuildError::Conflict) => {
                        self.issued = false;
                        self.source_issued = false;
                        self.status = "HLOD store changed during publication. Reopening".into();
                    }
                    Err(RebuildError::Unavailable(error)) => {
                        self.status = format!("HLOD cache update unavailable: {error}");
                    }
                }
            }
            return;
        }
        let Some(request) = self.request else {
            return;
        };
        let Some(pages) = &self.pages else {
            self.start_source(world, request);
            return;
        };
        let Some(recipe) = &self.recipe else { return };
        if self.issued {
            return;
        }
        let pages = pages.clone();
        let recipe = recipe.clone();
        let output = self.output.clone();
        let sequence = self.sequence.clone();
        self.issued = true;
        self.status = "Preparing current HLOD changes".into();
        self.worker = Some((
            request,
            Worker::Cook(AsyncComputeTaskPool::get().spawn(async move {
                let store = recipe.open_store_if_current(&output, || {
                    sequence.load(Ordering::Acquire) == request.sequence
                })?;
                if sequence.load(Ordering::Acquire) != request.sequence {
                    return Err("editor HLOD source request was withdrawn".into());
                }
                hlod::prepare_pages(&pages, &recipe, &store, request, None).map_err(Into::into)
            })),
        ));
    }

    fn start_source(&mut self, world: &WorldEditor, request: HlodRequest) {
        let Some(source) = self.source.clone() else {
            return;
        };
        if self.source_issued || self.source_invalidated {
            return;
        }
        let snapshot = match world.placement_source(self.space(), source.max_moves()) {
            Ok(Some(snapshot)) if snapshot.revision == request.source_generation => snapshot,
            Ok(_) => return,
            Err(error) => {
                self.status = format!("HLOD effective source unavailable: {error}");
                self.source_issued = true;
                return;
            }
        };
        let target = self.target.clone();
        let output = self.output.clone();
        let sequence = self.sequence.clone();
        let verified = self.verified.clone();
        let native = self.native_world.as_ref().unwrap_or(world.index()).clone();
        let forest = self.forest.as_ref().map(forest::Rebuild::diff_input);
        self.source_issued = true;
        self.status = "Resolving current editor HLOD placement pages".into();
        self.worker = Some((
            request,
            Worker::Source(IoTaskPool::get().spawn(async move {
                let footprint = forest.as_ref().map(|input| input.footprint(&snapshot));
                let current = || sequence.load(Ordering::Acquire) == request.sequence;
                let (resolved, proof) =
                    source.resolve(verified, &target, &output, snapshot, &native, current)?;
                let forest = forest
                    .zip(footprint)
                    .map(|(input, footprint)| input.changes(&resolved.pages, footprint, current))
                    .transpose()?;
                Ok(AcceptedSource {
                    resolved,
                    proof,
                    forest,
                })
            })),
        ));
    }

    fn start_publish(&mut self, request: HlodRequest, work: PreparedHlodCook) {
        let sequence = self.sequence.clone();
        let proof = self.verified.clone();
        self.status = "Publishing current HLOD cache changes".into();
        self.worker = Some((
            request,
            Worker::Publish(IoTaskPool::get().spawn(async move {
                let current = || sequence.load(Ordering::Acquire) == request.sequence;
                let verify_source = || proof.as_ref().is_none_or(|proof| proof.current());
                if !verify_source() {
                    return Err("editor input changed before HLOD publication".into());
                }
                work.publish_guarded(
                    request,
                    None,
                    PublicationGuard::new(&current, &verify_source),
                )
                .map_err(Into::into)
            })),
        ));
    }

    fn accept_publication(&mut self, request: HlodRequest, receipt: HlodCookReceipt) {
        // A disk snapshot can finish immediately before a new edit. Only a
        // receipt for the live editor request can be handed to a consumer.
        let published = receipt.publication;
        if self.request != Some(request) || published.index.request() != request {
            return;
        }
        self.status = format!(
            "HLOD cache updated ({} built, {} reused)",
            published.built, published.reused
        );
        info!(space = %self.target.space, ?request, built = published.built,
            reused = published.reused, removed = published.stats.removed_entries,
            decoded_pages = receipt.decoded_pages, placement_input_bytes = receipt.placement_payload_bytes,
            build_reads = ?receipt.build_reads, "editor committed current HLOD products");
        #[cfg(test)]
        {
            self.published = Some(published);
        }
    }
}
