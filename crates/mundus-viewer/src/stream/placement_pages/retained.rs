use super::*;
use crate::memory::{Account, Lease};

/// Decoded rows moved out of the first authenticated residual read. No draw or
/// resource residency is implied by keeping these records.
pub(super) struct RetainedDonorRows {
    pub(super) records: Vec<Placement>,
    pub(super) source_rows: usize,
    pub(super) bytes: u64,
    _host: Lease,
}

impl RetainedDonorRows {
    /// Optional retention cannot delay a required residual or leave its input
    /// modified when the account declines the charge.
    pub(super) fn extract(
        records: &mut Vec<Placement>,
        members: &[bool],
        account: Option<&Account>,
    ) -> Option<Arc<Self>> {
        let source_rows = records.len();
        let selected = records
            .iter()
            .zip(members)
            .filter_map(|(record, &member)| member.then_some(record));
        let (mut donors, bytes, host) = Self::reserve(selected, account?)?;
        let mut membership = members.iter().copied();
        donors.extend(records.extract_if(.., |_| membership.next() == Some(true)));
        Some(Arc::new(Self {
            records: donors,
            source_rows,
            bytes,
            _host: host,
        }))
    }

    pub(super) fn copy(
        records: &[Placement],
        source_rows: usize,
        account: Option<&Account>,
    ) -> Option<Arc<Self>> {
        let (mut donors, bytes, host) = Self::reserve(records.iter(), account?)?;
        donors.extend(records.iter().cloned());
        Some(Arc::new(Self {
            records: donors,
            source_rows,
            bytes,
            _host: host,
        }))
    }

    fn reserve<'a>(
        records: impl Iterator<Item = &'a Placement>,
        account: &Account,
    ) -> Option<(Vec<Placement>, u64, Lease)> {
        let mut count = 0;
        let mut bytes = size_of::<Self>()
            + size_of::<RetainedDonorPage>()
            + size_of::<PlacementPageId>()
            + 2 * size_of::<usize>();
        for placement in records {
            count += 1;
            bytes = bytes
                .checked_add(size_of::<Placement>())?
                .checked_add(placement.id.capacity())?
                .checked_add(placement.base.capacity())?
                .checked_add(placement.origin.as_ref().map_or(0, String::capacity))?;
        }
        if count == 0 {
            return None;
        }
        let bytes = u64::try_from(bytes).ok()?;
        let mut reservation = account.reserve_staged(0, bytes, 0)?;
        let mut donors = Vec::new();
        donors.try_reserve_exact(count).ok()?;
        if donors.capacity() != count {
            return None;
        }
        let (_, host) = reservation.confirm_upload_with_optional_host(bytes, 0, bytes);
        Some((donors, bytes, host.expect("positive optional host charge")))
    }
}

pub(super) struct RetainedDonorPage {
    pub(super) source: Weak<PlacementPages>,
    pub(super) generation: Entity,
    pub(super) revision: u64,
    pub(super) residual: Entity,
    pub(super) coverage: PackedForestCoverage,
    pub(super) rows: Arc<RetainedDonorRows>,
}

impl PageRoom {
    pub(super) fn install_retained_donor_rows(
        &mut self,
        id: PlacementPageId,
        entry: RetainedDonorPage,
    ) {
        if receipts::enabled() {
            debug!(target: "mundus_viewer::placement_page_receipts",
                ?id, generation = ?entry.generation, residual = ?entry.residual,
                retained_donor_rows = entry.rows.records.len(), retained_host_bytes = entry.rows.bytes,
                "placement retained donor records published");
        }
        self.retained_donors.insert(id, entry);
    }

    pub(super) fn retained_donor_rows(
        &self,
        page: PageDescriptor,
        source: &Arc<PlacementPages>,
        generation: Entity,
        incumbent: &PageDraws,
        omission: &PackedForestCoverage,
    ) -> Option<Arc<RetainedDonorRows>> {
        let retained = self.retained_donors.get(&page.id)?;
        (retained.source.as_ptr() == Arc::as_ptr(source)
            && retained.generation == generation
            && retained.revision == page.revision
            && incumbent.revision == page.revision
            && retained.residual == incumbent.draws.root
            && retained.coverage.same_membership(omission))
        .then(|| retained.rows.clone())
    }
}

pub(super) fn reclaim(stream: &mut Stream) {
    let Some(account) = &stream.model_host_account else {
        return;
    };
    if !stream.resident.values().any(|room| {
        room.pages
            .as_ref()
            .is_some_and(|pages| !pages.retained_donors.is_empty())
    }) {
        return;
    }
    let mut pressure = account.host_reclaim_pressure();
    if pressure == 0 {
        return;
    }
    let mut pages = 0;
    let mut bytes = 0;
    for room in stream
        .resident
        .values_mut()
        .filter_map(|room| room.pages.as_mut())
    {
        // In-flight recovery keeps the lease until its last reference drops.
        // Count only immediately releasable records toward pressure relief.
        for (_, cached) in room
            .retained_donors
            .extract_if(.., |_, cached| Arc::strong_count(&cached.rows) == 1)
        {
            pressure = pressure.saturating_sub(cached.rows.bytes);
            bytes += cached.rows.bytes;
            pages += 1;
            if pressure == 0 {
                break;
            }
        }
        if pressure == 0 {
            break;
        }
    }
    if pages != 0 {
        debug!(target: "mundus_viewer::placement_page_receipts", pages,
            reclaimed_host_bytes = bytes, remaining_host_pressure = pressure,
            "placement retained donor records reclaimed");
    }
}
