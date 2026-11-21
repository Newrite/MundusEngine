use super::*;
use std::collections::BTreeSet;

/// Before the first complete editor baseline there are no previous bindings.
/// Unpublished dirty allocations can be released, allowing startup edits to
/// finish even on devices with exactly enough memory for mandatory coverage.
#[derive(Default)]
pub(super) struct Bootstrap {
    pages: Vec<Option<Allocation>>,
    invalidated: BTreeSet<usize>,
}

impl Bootstrap {
    pub(super) fn next(&self) -> usize {
        self.invalidated
            .first()
            .copied()
            .unwrap_or(self.pages.len())
    }

    pub(super) fn invalidate(&mut self, i: usize) -> Option<Allocation> {
        let old = self.pages.get_mut(i)?.take()?;
        self.invalidated.insert(i);
        Some(old)
    }

    pub(super) fn has_allocations(&self) -> bool {
        self.pages.iter().any(Option::is_some)
    }

    pub(super) fn into_allocations(self) -> impl Iterator<Item = Allocation> {
        self.pages.into_iter().flatten()
    }

    fn insert(&mut self, i: usize, a: Allocation) {
        if i == self.pages.len() {
            self.pages.push(Some(a));
        } else {
            debug_assert!(self.pages[i].is_none());
            self.pages[i] = Some(a);
            self.invalidated.remove(&i);
        }
    }
}

impl TerrainStream {
    pub(super) fn stage_bootstrap(
        &mut self,
        a: Allocation,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let name = a.request.space.clone();
        let room = self.rooms.get_mut(&name).expect("admitted room");
        let i = room
            .source
            .index(a.request.coord)
            .expect("admitted coordinate");
        let bootstrap = room.bootstrap.as_mut().expect("initial coverage");
        bootstrap.insert(i, a);
        if bootstrap.next() as u64 == room.source.page_count() {
            let complete = room.bootstrap.take().unwrap();
            for allocation in complete.into_allocations() {
                self.attach(allocation, stream, commands)?;
            }
            self.published_bootstrap(&name);
        }
        Ok(())
    }
}
