# tests/parity/diag — pool-image forensic decoders (binary-parity debugging)

Independent, project-code-free decoders for **pool file-vdev images**. They
exist to diagnose binary-parity defects between the Rust engine (opool/ofs)
and live OpenZFS (the K4/K8/K9 work items) *without* trusting the project's
own decode paths: each script re-implements the on-disk format read directly
against the OpenZFS C headers (`module/zfs/*.c`, `include/sys/*.h`), so a
match/mismatch it reports is evidence about the **bytes on disk**, not about
the Rust engine.

These are **diagnostics, not gates**: they take a pool image (or images, for
A↔B comparison) as a CLI argument, print the decoded state, and exit 0. They
are **not** part of `make test`, `make parity`, or `make golden` — run them
by hand while investigating a parity failure.

## When to use which tool

| Tool | Decodes | Use it when |
|---|---|---|
| `dump_labels.py` | the 4 vdev labels: uberblock ring, config nvlist, rootbp target | first stop for any pool-level parity defect (C-import failure, wrong txg, guid drift) |
| `mos_root_oracle.py` | the MOS root block + its fletcher4 digest, verified the way C verifies it | a `BadChecksum` / `EIO` on the MOS root (the independent checksum oracle) |
| `decode_pool_dir.py` | MOS object 1 — the pool-directory ZAP (`root_dataset`, …) | A→B import fails in `dsl_pool_open` / root-dataset discovery |
| `decode_smaps.py` | space-map + metaslab-array + dsl_dir space-accounting state, per uberblock tree (txg) | `used`/`available` space parity defects; comparing the Rust-written (low-txg) tree vs the C-written (high-txg) tree |
| `decode_space_fields.py` | dsl_dir / dsl_dataset phys space fields (real values) | settling all-ones / zeroed space-field defects |
| `dump_dnode.py` | a MOS object's raw 512-B dnode (core + blkptr/bonus tail, hex) | deadlist / dnode-core / bonus-byte level byte comparisons |
| `extract_zpl_blocks.py` | MOS + data-objset trees → the 6 ZPL objects (dnode records, ZAP bodies, SA bonus) | generating **golden ZPL blocks from a live C pool** for K9 ZPL parity fixtures |
| `simulate_c_smap_load.py` | C's `space_map_load_length(SM_FREE)` decision on a space-map object | predicting whether C will `spl_panic` when importing an OxideFS pool (A→B safety) |

## Shared helpers

The decoders build on the tracked helpers in `tests/parity/` (the parent
directory — each script inserts it into `sys.path`):

- `mos_dump.py` / `mos_deep.py` — MOS dnode-array + tree walking (lz4/lzjb
  block decompression included),
- `nvlist_xdr.py` — the nvlist wire-format decoder,
- `label_compare.py` — label layout constants + the label walk used by
  `dump_labels.py`.

## Usage

All tools are pure-Python (3.x, stdlib only) and read-only:

```sh
python3 tests/parity/diag/dump_labels.py <pool-image> [<second-image> ...]
python3 tests/parity/diag/mos_root_oracle.py <pool-image>
python3 tests/parity/diag/decode_smaps.py <pool-image> [--low|--high|--all|--txg N]
python3 tests/parity/diag/simulate_c_smap_load.py <pool-image> [objid=29]
python3 tests/parity/diag/extract_zpl_blocks.py <pool-image>   # emits JSON + raw blocks
```

Compare an OxideFS-created image against a same-shape C-created image by
passing both (the tools that accept multiple images print one section per
image — that A↔B delta is the evidence).

## Provenance

Promoted 2026-10 out of the one-off `_`-prefixed diagnostics that were used
to find the K4/K8/K9 binary-parity defects (the `_diag_*` / `_scratch_*` /
`_raw_*` / `_c_smap_load` / `_oracle_croot` scripts in `tests/parity/`).
Only the generic, image-argument-driven decoders were kept; the defect-specific
one-offs (hardcoded pool paths, single-defect probes) were retired. The
`_`-prefix convention means "temporary / untracked" — these tools are now
part of the tracked test infrastructure and must stay free of hardcoded
host paths.
