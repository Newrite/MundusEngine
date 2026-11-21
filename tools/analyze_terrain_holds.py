"""Join movement guards to coarse-page publication for a cooked local terrain flight.

Supply the page grid from the measured world's terrain layout. Both frame counters
start at one and advance once per Update in the terrain-flight schedule. Recheck
that mapping against actual and proposed coverage and the complete resident
count on every row; an incompatible schedule or layout must fail the replay.
"""

import argparse
from collections import Counter, defaultdict
import csv
import json
from math import floor, isfinite
from pathlib import Path

from verify_frame_timeline import f32, require


class Pages:
    def __init__(self):
        self.pending = defaultdict(dict)
        self.resident = {}
        self.last_generation = 0

    def event(self, row):
        if row["lod"] != "coarse":
            return
        require(row["edit_epoch"] == "0", "live terrain edits require a separate replay")
        coord = int(row["page_x"]), int(row["page_z"])
        gen = int(row["generation"])
        event = row["event"]
        if event in ("gpu_release", "downgrade"):
            return  # Neither changes coarse demand, preparation or ownership.
        if event == "retire":
            require(self.resident.pop(coord, None) == gen, f"{coord}: retirement generation mismatch")
            return
        states = self.pending[coord]
        previous = states.get(gen)
        stages = {"request": None, "read": "request", "uploaded": "read", "gpu_ready": "uploaded", "attach": "gpu_ready"}
        if event in stages:
            if event == "request":
                require(gen > self.last_generation, f"{coord}/{gen}: generation reused or out of order")
                self.last_generation = gen
            require(previous == stages[event], f"{coord}/{gen}: {previous} -> {event}")
            if event == "attach":
                require(coord not in self.resident, f"{coord}: overlapping coarse owners")
                self.resident[coord] = gen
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


def replay(flight, terrain, origin, width, counts):
    require(len(origin) == len(counts) == 2 and all(map(isfinite, origin)) and
            isfinite(width) and width > 0 and min(counts) > 0, "invalid page grid")
    pages = Pages()
    events = iter(terrain)
    event = next(events, None)
    holds, stages = [], Counter()
    fully_prepared = same_update_publications = 0
    early_attachments = accepted_early_rows = 0
    space = None
    for i, row in enumerate(flight, 1):
        space = space or row["space"]
        require(row["space"] == space, f"row {i}: flight space changed")
        # The optional motion publisher runs before the guard. Other events for
        # this frame belong to the regular terrain update or subsequent extract.
        early = set()
        while event is not None and int(event["frame"]) == i and event.get("before_motion") == "true":
            require(event["event"] == "attach" and event["lod"] == "coarse" and event["space"] == space,
                    f"row {i}: unexpected pre-motion event")
            pages.event(event)
            early.add((int(event["page_x"]), int(event["page_z"])))
            early_attachments += 1
            event = next(events, None)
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
            event = next(events, None)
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
    return {"held_rows": len(holds), "held_recorder_intervals_ms": sum(h["interval_ms"] for h in holds),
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
    args = p.parse_args()
    try:
        with (args.route / "flight.csv").open(encoding="utf-8-sig", newline="") as flight, \
             (args.route / "terrain.csv").open(encoding="utf-8-sig", newline="") as terrain:
            result = replay(csv.DictReader(flight, strict=True), csv.DictReader(terrain, strict=True),
                            args.origin, args.page_width, args.page_counts)
        print(json.dumps(result, indent=2, allow_nan=False))
    except (OSError, ValueError, KeyError, csv.Error) as exc:
        p.exit(1, f"terrain hold replay: {exc}\n")


if __name__ == "__main__":
    main()
