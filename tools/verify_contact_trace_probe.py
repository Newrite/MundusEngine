"""Reduce frozen AO or contact draws from a completed viewer valley-still capture."""

import argparse
from collections import Counter, defaultdict
import csv
import json
import math
from pathlib import Path
import re
import struct

from lighting_gpu_timing import quantiles
from verify_frame_timeline import f32, require


PARENT = "render/deferred_lighting"
OFF = ("contact_steps_off_first", "contact_steps_off_second")
ON = ("contact_steps_on_first", "contact_steps_on_second")
ORDERED = {(OFF[0], ON[0], ON[1], OFF[1]): "abba", (ON[0], OFF[0], OFF[1], ON[1]): "baab"}
MIN_PER_ORDER = 24
PHASES = ("deferred", "opaque", "transparent")
MODES = ("enabled", "steps_zero", "compiled_off")
AO_CONTROL_EFFECTS = ("ao_paired", "ao_enabled_placebo", "ao_compiled_off_placebo")
AO_ORDERS = ("enabled_first", "enabled_last")
JITTER_PHASES = 8
MIN_PER_CONTROL_CELL = 4
MAX_CONTROL_CELL_SPREAD = 2
EFFECTS = "|".join(("contact", "ao", "ao_inclusive", *AO_CONTROL_EFFECTS))
PHASE_SPAN = re.compile(rf"(?:render/deferred_lighting/|render/)({EFFECTS})_replay_(deferred|opaque|transparent)_(enabled|steps_zero|compiled_off)_([01])")
PHASE_SEED = re.compile(rf"render/({EFFECTS})_replay_(opaque|transparent)_seed_(receiver|no_receiver)(?:_j([0-9a-f]{{16}}))?")
AO_SPANS = {"render/ssao": "dedicated_ms",
            "render/ssao/ssao_depth_preprocess": "ao_depth_ms",
            "render/ssao/ssao_evaluate": "ao_evaluate_ms",
            "render/ssao/ssao_reconstruct_half": "ao_reconstruct_ms"}
NORMAL_SPAN = re.compile(r"render/normal_replay_(forward|deferred)_(enabled|compiled_off)_([01])")
NORMAL_PHASES = ("forward", "deferred")
POSE_FIELDS = tuple(f"actual_{axis}" for axis in ("x", "y", "z", "qx", "qy", "qz", "qw"))


def rows(path):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        yield from csv.DictReader(stream, strict=True)


def interval(row):
    return int(row["begin_tick"]), int(row["end_tick"])


def sample_distribution(values):
    return {"n": len(values), **quantiles(values)}


def graph_clock(graph):
    if graph is None or graph["status"] != "ok" or graph["submitted"] != "true":
        return None
    begin, end = interval(graph)
    period = f32(graph["period_ns"])
    if 0 < begin < end and math.isfinite(period) and period > 0:
        return (begin, end), period
    return None


def valid_span(span, frame, graph, period):
    if span["status"] != "ok" or span["render_serial"] != frame["render_serial"]:
        return False
    submit = span["queue_id"], span["submission_id"]
    if (span["submission_status"], submit) not in (
        ("unattributed", ("", "")), ("confirmed", (frame["queue_id"], frame["submission_id"]))
    ):
        return False
    begin, end = interval(span)
    return (graph[0] <= begin < end <= graph[1] and int(span["delta_tick"]) == end - begin
            and f32(span["period_ns"]) == f32(frame["period_ns"]) == period
            and math.isclose(float(span["elapsed_ns"]), (end - begin) * period, rel_tol=2e-15))


def standing_rows(route, flight):
    setup = json.loads((route / "flight_setup.json").read_bytes())
    require(setup["profile"] == "valley-still", "Expected a valley-still route")
    events = list(rows(route / "standing_events.csv"))
    require(len(events) == 2, "Expected one complete standing hold")
    start, end = events
    first, last = (int(event["flight_row"]) for event in events)
    elapsed_start, elapsed_end = (float(event["elapsed_ms"]) for event in events)
    require(start["event"] == "hold_started" and end["event"] == "hold_finished"
            and all(event["hold"] == "1" and event["direction"] == "west" for event in events)
            and 0 < first < last <= len(flight) and start["cut"] == "false"
            and start["elapsed_ms"] == flight[first - 1]["elapsed_ms"]
            and end["elapsed_ms"] == flight[last - 1]["elapsed_ms"]
            and math.isfinite(elapsed_start) and math.isfinite(elapsed_end)
            and setup["hold_seconds"] > 0 and elapsed_end - elapsed_start >= setup["hold_seconds"] * 1000 - 1,
            "Invalid standing hold boundary")
    require(any(event["event"] == "completed" for event in rows(route / "flight_events.csv")),
            "Flight did not complete")
    pose = tuple(flight[first - 1][key] for key in POSE_FIELDS)
    require(all(math.isfinite(float(coordinate)) for coordinate in pose), "Invalid hold pose")
    for index in range(first, last + 1):
        row = flight[index - 1]
        elapsed = float(row["elapsed_ms"])
        require(elapsed_start <= elapsed <= elapsed_end and float(row["speed"]) == 0
                and all(row[key] == coordinate for key, coordinate in zip(POSE_FIELDS, pose)),
                f"Camera changed during the hold on row {index}")
        if elapsed >= elapsed_start + 1000:
            require(row["room_ready"] == "true" and row["guard"] == "stationary"
                    and int(row["required"]) == int(row["confirmed"]) > 0, f"Unready hold row {index}")
            yield index


def by_row(rows):
    values = {}
    for row in rows:
        index = int(row["flight_row"])
        if index <= 0 or index in values:
            raise ValueError(f"Invalid or duplicate flight row {index}")
        values[index] = row
    return values


def compare_spans(spans, frame, graph, period):
    """Accept one complete, nonoverlapping, order-balanced parent and four draws."""
    found = {}
    for span in spans:
        kind, path = span["kind"], span["path"]
        if (kind, path) == ("render", PARENT):
            label = "parent"
        elif kind == "encoder" and path.startswith(PARENT + "/") and path.rsplit("/", 1)[-1] in OFF + ON:
            label = path.rsplit("/", 1)[-1]
        else:
            continue
        if not valid_span(span, frame, graph, period):
            return None, f"invalid_{label}_span"
        if label in found:
            return None, f"duplicate_{label}"
        found[label] = interval(span)
    if set(found) != {"parent", *OFF, *ON}:
        return None, "incomplete_paired_draws"
    start, end = found.pop("parent")
    order = tuple(sorted(found, key=found.__getitem__))
    if (order not in ORDERED or found[order[0]][0] < start or found[order[-1]][1] > end
            or any(found[left][1] > found[right][0] for left, right in zip(order, order[1:]))):
        return None, "invalid_draw_order_or_parent"
    duration = {label: (end - begin) * period / 1e6 for label, (begin, end) in found.items()}
    off_a, off_b = (duration[name] for name in OFF)
    on_a, on_b = (duration[name] for name in ON)
    return {"order": ORDERED[order], "off_ms": (off_a + off_b) / 2, "on_ms": (on_a + on_b) / 2,
            "delta_ms": (on_a + on_b - off_a - off_b) / 2,
            "off_repeat_ms": abs(off_a - off_b), "on_repeat_ms": abs(on_a - on_b)}, "ok"


def compare_phases(spans, frame, graph, period, ao=False, inclusive=False, control_effect=None):
    phases = defaultdict(dict)
    validated = {}
    dedicated = {}
    effect = control_effect or ("ao_inclusive" if inclusive else "ao" if ao else "contact")
    jitter_receipts = {}
    for span in spans:
        path = span["path"]
        if ao and path in AO_SPANS:
            key = AO_SPANS[path]
            if key in dedicated or span["kind"] != "encoder" or not valid_span(span, frame, graph, period):
                return None, f"invalid_{key}"
            dedicated[key] = interval(span)
            continue
        if ao and path == "render/main_transmissive_pass_3d":
            return None, "unreplayed_transmissive_draws"
        seed = PHASE_SEED.fullmatch(path)
        if control_effect is not None and seed is not None and seed[1] != effect:
            return None, "unexpected_control_effect"
        if seed is not None and seed[1] == effect:
            _, phase, coverage, jitter = seed.groups()
            if (phase in validated or span["kind"] != "encoder"
                    or not valid_span(span, frame, graph, period)):
                return None, f"invalid_{phase}_receipt"
            if coverage == "no_receiver":
                return None, f"missing_{phase}_receiver_draw"
            validated[phase] = interval(span)
            if jitter is not None:
                jitter_receipts[phase] = jitter
            continue
        matched = PHASE_SPAN.fullmatch(path)
        if control_effect is not None and matched is not None and matched[1] != effect:
            return None, "unexpected_control_effect"
        if matched is None or matched[1] != effect:
            continue
        _, phase, mode, index = matched.groups()
        key = mode, int(index)
        kind = "encoder" if phase == "deferred" else "render"
        if kind != span["kind"] or key in phases[phase] or not valid_span(span, frame, graph, period):
            return None, f"invalid_{phase}_replay_span"
        phases[phase][key] = interval(span)
    if set(phases) != set(PHASES):
        return None, "incomplete_phases"
    if set(validated) != {"opaque", "transparent"}:
        return None, "missing_draw_receipt"
    control_receipt = {}
    if control_effect is not None:
        if set(jitter_receipts) != set(validated) or len(set(jitter_receipts.values())) != 1:
            return None, "inconsistent_control_jitter_receipts"
        control_receipt = {"jitter_bits": jitter_receipts["opaque"]}
    totals = {}
    orders = set()
    previous_end = 0
    if ao:
        if set(dedicated) != set(AO_SPANS.values()):
            return None, "incomplete_dedicated_ao"
        start, previous_end = dedicated["dedicated_ms"]
        for name in ("ao_depth_ms", "ao_evaluate_ms", "ao_reconstruct_ms"):
            begin, end = dedicated[name]
            if not start <= begin < end <= previous_end:
                return None, "misordered_dedicated_ao"
            start = end
    for phase in PHASES:
        items = phases[phase]
        available = (MODES[0], MODES[2]) if ao else (MODES if ("compiled_off", 0) in items else MODES[:2])
        if set(items) != {(mode, slot) for mode in available for slot in (0, 1)}:
            return None, f"incomplete_{phase}_arms"
        sequence = tuple(sorted(items, key=items.__getitem__))
        forward = tuple((mode, 0) for mode in available) + tuple((mode, 1) for mode in reversed(available))
        reverse = tuple((mode, 0) for mode in reversed(available)) + tuple((mode, 1) for mode in available)
        if (sequence not in (forward, reverse)
                or items[sequence[0]][0] < previous_end
                or any(items[a][1] > items[b][0] for a, b in zip(sequence, sequence[1:]))):
            return None, f"wrong_{phase}_order"
        final_start, previous_end = items[sequence[-1]]
        if phase in validated:
            seed_start, seed_end = validated[phase]
            if not items[sequence[-2]][1] <= seed_start < seed_end <= final_start:
                return None, f"misplaced_{phase}_receipt"
        orders.add("enabled_first" if sequence == forward else "enabled_last")
        pairs = {mode: [(items[(mode, i)][1] - items[(mode, i)][0]) * period / 1e6 for i in (0, 1)] for mode in available}
        means = {mode: sum(times) / 2 for mode, times in pairs.items()}
        metrics = {**means, **{f"{mode}_repeat_ms": abs(times[1] - times[0]) for mode, times in pairs.items()}}
        if ao:
            metrics["application_ms"] = means["enabled"] - means["compiled_off"]
        else:
            metrics["trace_ms"] = means["enabled"] - means["steps_zero"]
        if not ao and "compiled_off" in means:
            metrics["off_permutation_ms"] = means["steps_zero"] - means["compiled_off"]
            metrics["both_ms"] = means["enabled"] - means["compiled_off"]
        totals[phase] = metrics
    if len(orders) != 1:
        return None, "inconsistent_phase_order"
    if ao:
        clocks = {name: (end - begin) * period / 1e6 for name, (begin, end) in dedicated.items()}
        application = sum(values["application_ms"] for values in totals.values())
        partial = clocks["dedicated_ms"] + application
        repeat_spread = sum(values["enabled_repeat_ms"] + values["compiled_off_repeat_ms"] for values in totals.values())
        return {"order": orders.pop(), "phases": totals, **clocks, **control_receipt, "application_ms": application,
                "dedicated_plus_application_ms": partial,
                "dedicated_plus_application_with_repeat_spread_ms": partial + repeat_spread}, "ok"
    trace = sum(values["trace_ms"] for values in totals.values())
    record = {"order": orders.pop(), "phases": totals, "trace_ms": trace}
    if all("both_ms" in values for values in totals.values()):
        record["off_permutation_ms"] = sum(values["off_permutation_ms"] for values in totals.values())
        record["both_ms"] = sum(values["both_ms"] for values in totals.values())
        record["both_with_repeat_spread_ms"] = record["both_ms"] + sum(
            values["enabled_repeat_ms"] + values["compiled_off_repeat_ms"] for values in totals.values())
    return record, "ok"


def compare_normal_prepasses(spans, frame, graph, period, order):
    items = defaultdict(dict)
    ao_begin = None
    for span in spans:
        if span["path"] == "render/ssao":
            ao_begin = interval(span)[0]  # certified by compare_phases
        match = NORMAL_SPAN.fullmatch(span["path"])
        if match is None:
            continue
        stage, mode, slot = match.groups()
        key = mode, int(slot)
        if span["kind"] != "encoder" or key in items[stage] or not valid_span(span, frame, graph, period):
            return None, f"invalid_normal_{stage}_arm"
        items[stage][key] = interval(span)
    first, last = ("enabled", "compiled_off") if order == "enabled_first" else ("compiled_off", "enabled")
    expected = ((first, 0), (last, 0), (last, 1), (first, 1))
    if ao_begin is None:
        return None, "missing_normal_ao_boundary"
    phases = {}
    previous = 0
    for stage in NORMAL_PHASES:
        times = items[stage]
        if set(times) != set(expected):
            return None, f"incomplete_normal_{stage}_arms"
        for key in expected:
            begin, end = times[key]
            if not previous <= begin < end <= ao_begin:
                return None, f"misordered_normal_{stage}_arms"
            previous = end
        durations = {mode: [(times[(mode, i)][1] - times[(mode, i)][0]) * period / 1e6
                            for i in (0, 1)] for mode in (first, last)}
        normal_delta = (sum(durations["enabled"]) - sum(durations["compiled_off"])) / 2
        repeat_spread = sum(abs(pair[0] - pair[1]) for pair in durations.values())
        phases[stage] = {"delta_ms": normal_delta, "repeat_spread_ms": repeat_spread}
    return phases, "ok"


def control_assignment(frame):
    phase = frame % JITTER_PHASES
    slot = (frame // JITTER_PHASES + phase) % (2 * len(AO_CONTROL_EFFECTS))
    return phase, AO_CONTROL_EFFECTS[slot // 2], AO_ORDERS[slot % 2]


def halton(index, base):
    scale = 1.0
    position = 0.0
    while index:
        scale /= base
        position += (index % base) * scale
        index //= base
    return position - 0.5


def control_balance(pairs):
    counts = Counter((row["jitter_phase"], row["control_effect"], row["order"]) for row in pairs)
    balance = {}
    for phase in range(JITTER_PHASES):
        row = {effect: {order: counts[phase, effect, order] for order in AO_ORDERS}
               for effect in AO_CONTROL_EFFECTS}
        sizes = [size for orders in row.values() for size in orders.values()]
        if min(sizes) < MIN_PER_CONTROL_CELL or max(sizes) - min(sizes) > MAX_CONTROL_CELL_SPREAD:
            raise ValueError(f"Unbalanced AO replay control on jitter phase {phase}: {row}")
        balance[phase] = row
    return balance


def summarize_placebo(pairs):
    summary = {}
    for order in AO_ORDERS:
        cohort = [row for row in pairs if row["order"] == order]
        summary[order] = {
            "n": len(cohort),
            "placebo_delta_ms": sample_distribution([row["application_ms"] for row in cohort]),
            "abs_placebo_delta_ms": sample_distribution([abs(row["application_ms"]) for row in cohort]),
            "phases": {
                phase: {name: sample_distribution([row["phases"][phase][name] for row in cohort])
                        for name in ("application_ms", "enabled_repeat_ms", "compiled_off_repeat_ms")}
                for phase in PHASES},
        }
    return summary


def reduce(run, log_path, source, forward=False, ao=False, normal_prepass=False, inclusive=False,
           depth_normals=False, ao_replay_control=False):
    normal_prepass = normal_prepass or inclusive
    ao = ao or normal_prepass or depth_normals
    log = log_path.read_text(encoding="utf-8-sig")
    require(not re.search(r"\bERROR\b|Validation Error|panicked at", log), "Viewer reported an error")
    settings = [line for line in log.splitlines() if "main view lighting settings" in line]
    if ao:
        marker = ("frozen ambient occlusion and normal consumer timing probe enabled" if inclusive
                  else "frozen ambient occlusion shading timing probe enabled")
        normal_owner = ("added_normal_prepass: false, depth_normals: true" if depth_normals
                        else "added_normal_prepass: true")
        require(len(settings) == 1 and re.search(r"ambient_occlusion: Vbao\(.*quality: Low, resolution: Half,", settings[0])
                and "contact_shadows: Disabled" in settings[0] and normal_owner in settings[0]
                and marker in log, "Required low half AO view unavailable")
        require(("frozen ambient occlusion replay control enabled" in log) == ao_replay_control,
                "AO replay control does not match the selected reducer")
        if ao_replay_control:
            require("mode=DLAA " in log, "Jitter replay control requires native DLAA")
            require("frozen ao replay draw sequence diverged" not in log,
                    "Prepared draws diverged during the AO replay control")
        if depth_normals:
            geometry = [line for line in log.splitlines() if "VBAO geometry bound from native depth" in line]
            require(geometry and all("normal_attachment=false" in line for line in geometry),
                    "Raw depth geometry or absence of the normal attachment unavailable")
        if normal_prepass:
            require("frozen normal prepass timing probe enabled" in log, "Normal prepass witness unavailable")
    else:
        marker = "frozen forward and transparent contact timing probe enabled" if forward else "frozen deferred contact timing probe enabled"
        require(len(settings) == 1 and re.search(r"contact_shadows: Enabled\(", settings[0])
                and marker in log, "Probe or contact settings unavailable")
    receipts = []
    if forward or ao:
        effect = "ao_inclusive" if inclusive else "ao" if ao else "contact"
        marker = f"frozen {effect} replay draw receipt"
        receipts = [line for line in log.splitlines() if marker in line]
        require(any("kind=\"opaque\"" in line and re.search(r"replay_draw_tags: [13]\b", line) for line in receipts)
                and any("kind=\"transparent\"" in line and re.search(r"replay_draw_tags: [23]\b", line) for line in receipts),
                "Missing active terrain receiver or authored-water variants")

    route = run / "route"
    flight = list(rows(route / "flight.csv"))
    hold = list(standing_rows(route, flight))
    pass_rows = list(rows(route / "gpu_pass_rows.csv"))
    frames = by_row(row for row in pass_rows if row["record"] == "frame")
    graphs = by_row(rows(route / "gpu_frame_timing.csv"))
    spans = defaultdict(list)
    for row in pass_rows:
        if row["record"] == "span":
            spans[int(row["flight_row"])].append(row)
    submissions = [(entry["queue_id"], entry["submission_id"]) for entry in frames.values()
                   if entry["submission_status"] == "confirmed"]
    require(all(queue and submit for queue, submit in submissions) and len(set(submissions)) == len(submissions),
            "Missing or duplicate confirmed submission identity")

    selected, rejected = [], Counter()
    for index in hold:
        frame = frames.get(index)
        clock = graph_clock(graphs.get(index))
        if not frame or frame["submission_status"] != "confirmed" or not frame["render_serial"] or clock is None:
            rejected["missing_confirmed_graph_or_submission"] += 1
            continue
        bounds, period = clock
        if (frame["status"] not in ("mapped", "partial_timestamps") or int(frame["omitted_spans"]) != 0
                or {int(span["ordinal"]) for span in spans[index]} != set(range(len(spans[index])))
                or len(spans[index]) != int(frame["span_count"])):
            rejected["incomplete_recorder"] += 1
            continue
        control_effect = None
        if ao_replay_control:
            app_frame = int(frame["app_frame"])
            jitter_phase, control_effect, expected_order = control_assignment(app_frame)
        if ao or forward:
            pair, reason = compare_phases(spans[index], frame, bounds, period, ao, inclusive, control_effect)
        else:
            pair, reason = compare_spans(spans[index], frame, bounds, period)
        if pair is None:
            require(not ao_replay_control, f"Invalid AO control on complete frame {index}: {reason}")
            rejected[reason] += 1
            continue
        if ao_replay_control:
            jitter = struct.unpack(">ff", bytes.fromhex(pair["jitter_bits"]))
            expected = (halton(jitter_phase, 2), halton(jitter_phase, 3))
            require(pair["order"] == expected_order and jitter[0] == expected[0] and abs(jitter[1] - expected[1]) <= 1e-7,
                    f"Wrong replay order or physical jitter on frame {index}: {pair['order']}, {jitter}")
            pair.update(control_effect=control_effect, jitter_phase=jitter_phase, app_frame=app_frame)
        if normal_prepass:
            prep, reason = compare_normal_prepasses(spans[index], frame, bounds, period, pair["order"])
            if prep is None:
                rejected[reason] += 1
                continue
            delta = sum(stage["delta_ms"] for stage in prep.values())
            spread = sum(stage["repeat_spread_ms"] for stage in prep.values())
            pair.update(normal_prepasses=prep, normal_prepass_ms=delta,
                        dedicated_application_and_prepass_ms=pair["dedicated_plus_application_ms"] + delta,
                        partial_with_repeat_spread_ms=pair["dedicated_plus_application_with_repeat_spread_ms"] + delta + spread)
            if inclusive:
                total = pair.pop("dedicated_application_and_prepass_ms")
                upper = pair.pop("partial_with_repeat_spread_ms")
                pair.update(inclusive_ao_ms=total, inclusive_ao_with_repeat_spread_ms=upper,
                            inclusive_ao_minus_repeat_spread_ms=2 * total - upper)
        if depth_normals and control_effect in (None, "ao_paired"):
            total = pair["dedicated_plus_application_ms"]
            upper = pair["dedicated_plus_application_with_repeat_spread_ms"]
            pair.update(inclusive_ao_ms=total, inclusive_ao_with_repeat_spread_ms=upper,
                        inclusive_ao_minus_repeat_spread_ms=2 * total - upper)
        selected.append({"flight_row": index, "queue_id": frame["queue_id"], "submission_id": frame["submission_id"], **pair})

    placebos = {}
    if ao_replay_control:
        balance = control_balance(selected)
        for effect in AO_CONTROL_EFFECTS[1:]:
            cohort = [row for row in selected if row["control_effect"] == effect]
            for row in cohort:
                row.pop("dedicated_plus_application_ms")
                row.pop("dedicated_plus_application_with_repeat_spread_ms")
            placebos[effect] = {"summary": summarize_placebo(cohort), "pairs": cohort}
        selected = [row for row in selected if row["control_effect"] == "ao_paired"]
    summary = {}
    for order in (AO_ORDERS if forward or ao else ORDERED.values()):
        pairs = [row for row in selected if row["order"] == order]
        require(len(pairs) >= MIN_PER_ORDER, f"Insufficient {order} draw pairs: {len(pairs)} valid, rejected={rejected}")
        if ao:
            summary[order] = {"n": len(pairs)}
            for name in (*AO_SPANS.values(), "application_ms", "dedicated_plus_application_ms",
                         "dedicated_plus_application_with_repeat_spread_ms"):
                summary[order][name] = sample_distribution([row[name] for row in pairs])
            summary[order]["phases"] = {
                phase: {name: sample_distribution([row["phases"][phase][name] for row in pairs])
                        for name in ("application_ms", "enabled_repeat_ms", "compiled_off_repeat_ms")}
                for phase in PHASES}
            if inclusive or depth_normals:
                for name in ("inclusive_ao_ms", "inclusive_ao_with_repeat_spread_ms", "inclusive_ao_minus_repeat_spread_ms"):
                    summary[order][name] = sample_distribution([row[name] for row in pairs])
            if normal_prepass:
                summary[order]["normal_prepass_ms"] = sample_distribution([row["normal_prepass_ms"] for row in pairs])
                if not inclusive:
                    for name in ("dedicated_application_and_prepass_ms", "partial_with_repeat_spread_ms"):
                        summary[order][name] = sample_distribution([row[name] for row in pairs])
                summary[order]["normal_prepasses"] = {
                    stage: {name: sample_distribution([row["normal_prepasses"][stage][name] for row in pairs])
                            for name in ("delta_ms", "repeat_spread_ms")}
                    for stage in NORMAL_PHASES}
        elif forward:
            summary[order] = {"n": len(pairs), "compiled_off_n": sum("both_ms" in row for row in pairs),
                              "trace_ms": sample_distribution([row["trace_ms"] for row in pairs]),
                              "phases": {phase: {} for phase in PHASES}}
            for name in ("off_permutation_ms", "both_ms", "both_with_repeat_spread_ms"):
                values = [row[name] for row in pairs if name in row]
                summary[order][name] = sample_distribution(values) if len(values) >= MIN_PER_ORDER else None
            for phase in PHASES:
                for name in ("trace_ms", "off_permutation_ms", "both_ms", "enabled_repeat_ms", "steps_zero_repeat_ms", "compiled_off_repeat_ms"):
                    values = [row["phases"][phase][name] for row in pairs if name in row["phases"][phase]]
                    summary[order]["phases"][phase][name] = sample_distribution(values) if len(values) >= MIN_PER_ORDER else None
        else:
            summary[order] = {key: sample_distribution([row[key] for row in pairs])
                              for key in ("off_ms", "on_ms", "delta_ms", "off_repeat_ms", "on_repeat_ms")}
    if depth_normals:
        scope = "Dedicated half VBAO using the real native depth geometry and exact paired AO shading. The view has no normal attachment and each combined duration comes from one confirmed submission."
    elif inclusive:
        scope = "Dedicated half VBAO, matched normal attachment prepasses and combined AO application and normal-dependent shading. Every addition is formed inside one confirmed submission."
    elif normal_prepass:
        scope = "Dedicated half VBAO, AO application replay on the original prepass and separately paired forward and deferred prepasses with and without the normal attachment. The normal-dependent changes elsewhere in shading remain unresolved."
    elif ao:
        scope = "Dedicated half VBAO and paired application in deferred, opaque and transparent shading. The original depth, normal and deferred prepasses are shared by both draw arms. The cost attributable to enabling that normal prepass and its other consumers remains unresolved."
    elif forward:
        scope = "Prepared deferred, opaque and transparent shading. Identical draws, three contact modes. Probe copies and view-uniform preparation are outside the comparison."
    else:
        scope = "Prepared deferred G-buffer, contact-capable shader on/off step uniform. Forward/transparent and off permutation overhead are outside this control."
    result = {"scope": scope, "source": source, "hold_rows": len(hold),
              "focus_measured": False, "display_timing_measured": False,
              "draw_receipts": receipts, "invalid_joins": rejected, "summary": summary, "pairs": selected}
    if ao_replay_control:
        result.update(jitter_balance=balance, placebos=placebos)
    if inclusive:
        for row in (*summary.values(), *selected):
            row["combined_ao_and_normal_shading_ms"] = row.pop("application_ms")
            row["dedicated_plus_combined_shading_ms"] = row.pop("dedicated_plus_application_ms")
            row["dedicated_plus_combined_shading_with_repeat_spread_ms"] = row.pop(
                "dedicated_plus_application_with_repeat_spread_ms")
            for phase in row["phases"].values():
                phase["combined_ao_and_normal_shading_ms"] = phase.pop("application_ms")
    if inclusive or depth_normals:
        upper_p95 = max(stats["inclusive_ao_with_repeat_spread_ms"]["p95"] for stats in summary.values())
        lower_p95 = min(stats["inclusive_ao_minus_repeat_spread_ms"]["p95"] for stats in summary.values())
        result["observed_p95_range_ms"] = [lower_p95, upper_p95]
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path, help="capture directory containing route/ from a valley-still flight")
    parser.add_argument("--log", type=Path, required=True, help="viewer log containing the active probe receipts")
    parser.add_argument("--source", help="optional source revision or binary identifier for the report")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--forward", action="store_true", help="reduce all three frozen contact shading phases")
    modes.add_argument("--ao", action="store_true", help="reduce dedicated AO and frozen AO application")
    modes.add_argument("--normal-prepass", action="store_true", help="also require the paired normal prepasses")
    modes.add_argument("--inclusive-ao", action="store_true", help="include normal consumers in the shading contrast")
    modes.add_argument("--depth-normals", action="store_true", help="require native depth geometry and no normal attachment")
    parser.add_argument("--ao-replay-control", action="store_true", help="require jitter-balanced paired and placebo draws")
    args = parser.parse_args()
    if args.ao_replay_control and not args.depth_normals:
        parser.error("--ao-replay-control requires --depth-normals")
    try:
        result = reduce(args.run, args.log, args.source, args.forward, args.ao, args.normal_prepass,
                        args.inclusive_ao, args.depth_normals, args.ao_replay_control)
    except (OSError, ValueError, KeyError) as error:
        parser.exit(2, f"{args.run}: {error}\n")
    report = ("ao-depth-normals-control-report.json" if args.ao_replay_control else
              "ao-depth-normals-report.json" if args.depth_normals else
              "ao-inclusive-report.json" if args.inclusive_ao else
              "ao-normal-prepass-report.json" if args.normal_prepass else
              "ao-application-report.json" if args.ao else "contact-trace-report.json")
    (args.run / report).write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(result["summary"], indent=2))


if __name__ == "__main__":
    main()
