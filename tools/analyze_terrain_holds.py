"""Join movement guards to coarse-page publication for a cooked local terrain flight.

Supply the page grid from the measured world's terrain layout. Both frame counters
start at one and advance once per Update in the terrain-flight schedule. Recheck
that mapping against actual and proposed coverage and the complete resident
count on every row; an incompatible schedule or layout must fail the replay.
"""

import argparse
from collections import Counter, OrderedDict, defaultdict
import csv
import json
from math import floor, isfinite
from pathlib import Path

from verify_frame_timeline import f32, require


class Pages:
    def __init__(self):
        self.pending = defaultdict(dict)
        self.resident = {}
        self.materials = {}
        self.last_generation = 0
        self.retained = {}
        self.reused = self.retained_bytes = self.peak_retained = 0
        self.released_retained = {}
        self.releasing_bytes = 0

    def event(self, row):
        self.apply(row)
        if "retained_coarse_bytes" in row:
            require(self.retained_bytes == int(row["retained_coarse_bytes"])
                    and self.retained_bytes + self.releasing_bytes <= int(row["gpu_reserved_bytes"]),
                    f"frame {row['frame']}: inactive reservation mismatch")

    def apply(self, row):
        if row["lod"] != "coarse":
            return
        require(row["edit_epoch"] == "0", "live terrain edits require a separate replay")
        coord = int(row["page_x"]), int(row["page_z"])
        gen = int(row["generation"])
        event = row["event"]
        if event == "retain":
            require(self.resident.pop(coord, None) == gen and coord not in self.retained
                    and self.materials.pop(coord, None) == row["material_handle"],
                    f"{coord}: retained a nonresident or duplicate generation")
            size = int(row["page_gpu_bytes"])
            self.retained[coord] = (gen, row["material_handle"], size)
            self.retained_bytes += size
            self.peak_retained = max(self.peak_retained, self.retained_bytes)
            return
        if event == "retire_retained" or (event == "attach" and coord in self.retained):
            stored = self.retained.pop(coord, None)
            require(stored == (gen, row["material_handle"], int(row["page_gpu_bytes"])),
                    f"{coord}: retained generation, material or charge changed")
            self.retained_bytes -= stored[2]
            if event == "attach":
                require(coord not in self.resident and not self.pending.get(coord), f"{coord}: duplicate warm owner")
                self.resident[coord] = gen
                self.materials[coord] = stored[1]
                self.reused += 1
            else:
                self.released_retained[gen] = coord, stored[1], stored[2]
                self.releasing_bytes += stored[2]
            return
        if event == "gpu_release":
            require(coord not in self.retained or self.retained[coord][0] != gen, f"{coord}: renderer released retained allocation")
            require(self.resident.get(coord) != gen, f"{coord}: renderer released live coarse allocation")
            retired = self.released_retained.pop(gen, None)
            if retired:
                require(retired == (coord, row["material_handle"], int(row["page_gpu_bytes"])),
                        f"{coord}: mismatched retained GPU release")
                self.releasing_bytes -= retired[2]
        if event in ("gpu_release", "downgrade"):
            return  # Neither changes coarse demand, preparation or ownership.
        if event == "retire":
            self.materials.pop(coord, None)
            require(self.resident.pop(coord, None) == gen, f"{coord}: retirement generation mismatch")
            return
        states = self.pending[coord]
        previous = states.get(gen)
        stages = {"request": None, "read": "request", "uploaded": "read", "gpu_ready": "uploaded", "attach": "gpu_ready"}
        if event in stages:
            if event == "request":
                require(coord not in self.retained, f"{coord}: duplicate read for cached allocation")
                require(gen > self.last_generation, f"{coord}/{gen}: generation reused or out of order")
                self.last_generation = gen
            require(previous == stages[event], f"{coord}/{gen}: {previous} -> {event}")
            if event == "attach":
                require(coord not in self.resident, f"{coord}: overlapping coarse owners")
                self.resident[coord] = gen
                self.materials[coord] = row.get("material_handle")
                del states[gen]
            else:
                states[gen] = event
        elif event in ("discard", "failed"):
            require(previous is not None, f"{coord}/{gen}: {event} without request")
            del states[gen]
        else:
            raise ValueError(f"unsupported coarse page event {event}")
        if not states:
            del self.pending[coord]


def window(row, prefix, origin, width, counts):
    cells = []
    for axis, offset, count in zip(("x", "z"), origin, counts, strict=True):
        position = f32(row[f"{prefix}_{axis}"])
        require(isfinite(position), f"invalid {prefix} position")
        center = min(count - 1, max(0, floor((position - offset) / width)))
        cells.append(range(max(0, center - 1), min(count, center + 2)))
    return [(x, z) for z in cells[1] for x in cells[0]]


class RetentionReplay:
    """Replay retire-to-request reuse on the recorded single immutable local room."""
    def __init__(self, capacity):
        self.capacity = capacity
        self.cached = OrderedDict()
        self.bytes = self.peak = self.peak_combined = 0
        self.candidate = set()
        self.hits = self.requests = self.hit_logical_bytes = 0
        self.held = Counter()
        self.additional = Counter()
        self.unrequested_or_ineligible = Counter()

    def event(self, row):
        if row["lod"] == "coarse":
            coord = int(row["page_x"]), int(row["page_z"])
            gen = int(row["generation"])
            if row["event"] == "request":
                self.requests += 1
                if coord in self.cached:
                    self.candidate.add(gen)
                    self.bytes -= self.cached.pop(coord)
                    self.hits += 1
                    self.hit_logical_bytes += int(row["logical_bytes"])
            elif row["event"] in ("attach", "discard", "failed"):
                self.candidate.discard(gen)
            elif row["event"] == "retire":
                size = int(row["page_gpu_bytes"])
                self.bytes -= self.cached.pop(coord, 0)
                shortage = max(0, self.bytes + size - self.capacity)
                if 0 < size <= self.capacity and (not shortage or next(iter(self.cached.values()), 0) >= shortage):
                    if shortage:
                        self.bytes -= self.cached.popitem(last=False)[1]
                    self.cached[coord] = size
                    self.bytes += size
        self.peak = max(self.peak, self.bytes)
        self.peak_combined = max(self.peak_combined, self.bytes + int(row["gpu_reserved_bytes"]))

    def guard(self, leg, blockers):
        eligible = bool(blockers) and all(b["page"] in self.cached or
                                           self.candidate.intersection(b["pending"]) for b in blockers)
        if eligible:
            self.held[leg] += 1
            if any(set(b["pending"].values()) != {"gpu_ready"} for b in blockers):
                self.additional[leg] += 1
        else:
            self.unrequested_or_ineligible[leg] += 1

    def report(self):
        return dict(capacity_bytes=self.capacity, peak_idle_bytes=self.peak,
                    peak_baseline_reserved_plus_idle_bytes=self.peak_combined, requests=self.requests,
                    prior_allocation_hits=self.hits, hit_logical_bytes=self.hit_logical_bytes,
                    held_rows_with_prior_allocation_by_leg=dict(self.held),
                    eligible_holds_with_unconfirmed_page_by_leg=dict(self.additional),
                    other_held_rows_by_leg=dict(self.unrequested_or_ineligible))


def replay(flight, terrain, origin, width, counts, retention_bytes=0):
    require(len(origin) == len(counts) == 2 and all(map(isfinite, origin)) and
            isfinite(width) and width > 0 and min(counts) > 0, "invalid page grid")
    require(retention_bytes >= 0, "negative retention budget")
    retention = RetentionReplay(retention_bytes) if retention_bytes else None
    pages = Pages()
    events = iter(terrain)
    event = next(events, None)
    holds, stages = [], Counter()
    fully_prepared = same_update_publications = 0
    early_attachments = accepted_early_rows = early_reuses = 0
    reused_by_leg = Counter()
    space = None
    for i, row in enumerate(flight, 1):
        space = space or row["space"]
        require(row["space"] == space, f"row {i}: flight space changed")
        # The optional motion publisher runs before the guard. Other events for
        # this frame belong to the regular terrain update or subsequent extract.
        early = set()
        prior_reuses = pages.reused
        while event is not None and int(event["frame"]) == i and event.get("before_motion") == "true":
            require(event["event"] == "attach" and event["lod"] == "coarse" and event["space"] == space,
                    f"row {i}: unexpected pre-motion event")
            pages.event(event)
            if retention:
                retention.event(event)
            early.add((int(event["page_x"]), int(event["page_z"])))
            early_attachments += 1
            event = next(events, None)
        early_reuses += pages.reused - prior_reuses
        moving_leg = int(row["leg"]) > 0
        blockers = []
        if moving_leg:
            core = window(row, "proposed", origin, width, counts)
            require(early <= set(core), f"row {i}: early attachment outside proposed core")
            missing = [c for c in core if c not in pages.resident]
            require((len(core), len(core) - len(missing)) ==
                    (int(row["proposed_required"]), int(row["proposed_confirmed"])),
                    f"row {i}: proposed coverage differs from pre-update replay")
            if row["guard"] == "held":
                for cell in missing:
                    pending = pages.pending.get(cell, {})
                    stages.update([",".join(sorted(pending.values())) or "unrequested"])
                    blockers.append({"page": cell, "pending": dict(pending)})
                if retention:
                    retention.guard(int(row["leg"]), blockers)
                require(missing or row["room_ready_before"] == "false", f"row {i}: unexplained hold")
                holds.append({"flight_row": i, "leg": int(row["leg"]), "room_ready_before": row["room_ready_before"],
                              "interval_ms": float(row["frame_interval_ms"]), "missing": blockers})
            elif row["guard"] == "accepted":
                accepted_early_rows += bool(early)
                require(not missing and row["room_ready_before"] == "true", f"row {i}: accepted without coverage")
        while event is not None and int(event["frame"]) <= i:
            frame = int(event["frame"])
            require(frame == i, f"row {i}: unordered terrain frame {frame}")
            require(event.get("before_motion", "false") == "false", f"row {i}: invalid or out-of-order motion phase")
            if event["space"] == space:
                pages.event(event)
                if retention:
                    retention.event(event)
            event = next(events, None)
        if pages.reused > prior_reuses:
            reused_by_leg[int(row["leg"])] += pages.reused - prior_reuses
        if blockers:
            for blocker in blockers:
                blocker["resident_after_update"] = pages.resident.get(blocker["page"])
            all_ready = all(set(b["pending"].values()) == {"gpu_ready"} for b in blockers)
            same_generations = all(b["resident_after_update"] in b["pending"] for b in blockers)
            fully_prepared += all_ready
            same_update_publications += all_ready and same_generations
        # The flight recorder reads the actual pose and live coarse count after terrain::update().
        require(len(pages.resident) == int(row["coarse"]), f"row {i}: coarse resident count mismatch")
        if moving_leg:
            core = window(row, "actual", origin, width, counts)
            require(len(core) == int(row["required"]) == int(row["confirmed"]) and
                    all(c in pages.resident for c in core), f"row {i}: actual eye lacks confirmed coverage")
    require(space is not None and event is None, "empty flight or unjoined terrain frame")
    return {"reused_coarse_allocations": pages.reused, "reused_coarse_allocations_by_leg": dict(reused_by_leg),
            "pre_motion_reused_coarse_allocations": early_reuses, "peak_retained_coarse_bytes": pages.peak_retained,
            "retained_releases_pending_at_last_frame": len(pages.released_retained),
            **({"retention_replay": retention.report()} if retention else {}),
            "held_rows": len(holds), "held_recorder_intervals_ms": sum(h["interval_ms"] for h in holds),
            "pre_motion_attachments": early_attachments, "accepted_rows_with_pre_motion_attachments": accepted_early_rows,
            "missing_page_observations_by_last_event": dict(stages),
            "held_rows_all_missing_gpu_ready": fully_prepared,
            "held_rows_all_missing_gpu_ready_and_attached_this_update": same_update_publications, "holds": holds}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("route", type=Path)
    p.add_argument("--origin", nargs=2, type=float, required=True, metavar=("X", "Z"))
    p.add_argument("--page-width", type=float, required=True)
    p.add_argument("--page-counts", nargs=2, type=int, required=True, metavar=("COLUMNS", "ROWS"))
    p.add_argument("--retained-coarse-bytes", type=int, default=0, help="replay inactive cooked coarse allocation reuse")
    p.add_argument("--expect-retained-coarse-bytes", type=int, metavar="BYTES",
                   help="verify the measured inactive high-water mark against the configured ceiling")
    args = p.parse_args()
    try:
        with (args.route / "flight.csv").open(encoding="utf-8-sig", newline="") as flight, \
             (args.route / "terrain.csv").open(encoding="utf-8-sig", newline="") as terrain:
            result = replay(csv.DictReader(flight, strict=True), csv.DictReader(terrain, strict=True),
                            args.origin, args.page_width, args.page_counts, args.retained_coarse_bytes)
        if args.expect_retained_coarse_bytes is not None:
            require(0 <= result["peak_retained_coarse_bytes"] <= args.expect_retained_coarse_bytes,
                    "inactive allocation high-water mark exceeds configured ceiling")
        print(json.dumps(result, indent=2, allow_nan=False))
    except (OSError, ValueError, KeyError, csv.Error) as exc:
        p.exit(1, f"terrain hold replay: {exc}\n")


if __name__ == "__main__":
    main()
