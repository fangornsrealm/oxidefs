#!/usr/bin/env python3
"""bench_table.py — render the bench-lifecycle table.

Usage: bench_table.py <bench_ops.tsv> <output tsv|md>

The table: rows = backends, columns = the lifecycle-suite iterations (the
op registry, in the suite's order — 31 columns; the two add-ops fold into
one `add_vdev`, the redundant tail's corrupt/import/scrub into one
`corrupt_rebuild`; umount/export_pool appear twice on the redundant flow
and render in BOTH their column slots).

Cell value = `STATUS ms`: the worst status across the repeats (FAIL >
SKIP > PASS) + the MEDIAN ms of the timed repeats. `–` = the op is not in
that vdev's tail (single: corrupt_rebuild; redundant: attach/scrub) or
was never reached (the pass stopped at an earlier FAIL).

The tsv layout is one block per (vdev, feature): the first row is the
column header (the header's cell 0 = vdev, cell 1 = feature, then the
columns); each following row = one backend (cell 0 = backend name, cell 1
= feature, then the cells).
"""
import sys

COLS = """create_pool create_dataset mount create_dirs create_files
rename_file rename_dir remove_file remove_dir
change_permissions change_timestamps
snapshot_s1 clone snapshot_s2 destroy_clone destroy_snapshot_s2
hold_release recursive_snapshot defer_destroy promote
send_recv_full send_recv_incremental send_recv_raw send_recv_resume send_recv_force
attach_second_leg scrub_after_attach
corrupt_rebuild add_vdev
umount export_pool""".split()

BACKEND_ORDER = ["zfs", "oxide-fuse", "oxide-kernel",
                 "oxide-fuse-driver", "freebsd-kmod", "freebsd-fuse"]
STATUS_ORDER = {"PASS": 0, "SKIP": 1, "FAIL": 2}


def load(path):
    rows = {}
    with open(path) as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) < 6:
                continue
            backend, vdev, feature, op, status, ms = parts[:6]
            ms = int(ms) if ms.isdigit() else None
            rows.setdefault((vdev, feature, backend), {}) \
                 .setdefault(op, []).append((status, ms))
    return rows


def median_ms(samples):
    vals = sorted(ms for (st, ms) in samples if ms is not None)
    if not vals:
        return None
    n = len(vals)
    return vals[n // 2] if n % 2 else (vals[n // 2 - 1] + vals[n // 2]) // 2


def worst(statuses):
    return max(statuses, key=lambda s: STATUS_ORDER.get(s, 0)) if statuses else ""


def unavailable(data):
    # A backend recorded as not-available (the freebsd rows on a non-FreeBSD
    # host): the whole row is a documented SKIP (not a per-column dash).
    if not data:
        return False
    ops = set(data.keys())
    return ops == {"__unavailable__"} or "__unavailable__" in ops and ops <= {"__unavailable__"}


def cell(data, col):
    if not data:
        return "–"
    if unavailable(data):
        return "SKIP"
    if col not in data:
        return "–"
    st = worst([s for (s, _) in data[col]])
    ms = median_ms(data[col])
    return (st or "–") + (" " + str(ms) if ms is not None else "")


def backends_in(rows):
    seen = []
    for (v, f, b) in rows:
        if b not in seen:
            seen.append(b)
    seen.sort(key=lambda b: BACKEND_ORDER.index(b) if b in BACKEND_ORDER else 9)
    return seen


def vdev_feature_pairs(rows):
    pairs = []
    for (v, f, b) in rows:
        if (v, f) not in pairs:
            pairs.append((v, f))
    # Stable, input order (the matrix order: vdev-major).
    return pairs


def render_tsv(rows):
    backends = backends_in(rows)
    out = []
    for (v, f) in vdev_feature_pairs(rows):
        out.append("\t".join([v, f] + COLS))
        for b in backends:
            data = rows.get((v, f, b))
            out.append("\t".join([b, f] + [cell(data, c) for c in COLS]))
        out.append("")
    return "\n".join(out)


def render_md(rows):
    backends = backends_in(rows)
    out = ["# bench-lifecycle — the full-iteration benchmark", "",
           "Rows = backends; columns = the lifecycle-suite iterations. Cell = "
           "`STATUS median-ms` (worst status + median over the repeats). "
           "`–` = not in that vdev's tail, or the pass stopped before it.", ""]
    for (v, f) in vdev_feature_pairs(rows):
        out.append(f"## vdev `{v}` — feature `{f}`")
        out.append("")
        out.append("| backend | " + " | ".join(COLS) + " |")
        out.append("|" + "---|" * (len(COLS) + 1))
        for b in backends:
            data = rows.get((v, f, b))
            out.append("| " + b + " | " + " | ".join(cell(data, c) for c in COLS) + " |")
        out.append("")
    return "\n".join(out)


def main():
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    rows = load(sys.argv[1])
    if not rows:
        print("(no cells recorded)", file=sys.stderr)
        return 1
    fmt = sys.argv[2]
    if fmt == "md":
        print(render_md(rows))
    else:
        print(render_tsv(rows))
    return 0


if __name__ == "__main__":
    sys.exit(main())
