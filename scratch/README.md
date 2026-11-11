# `scratch/` — one-off working space (git-ignored)

Everything in this directory is **throwaway, per-session working space** and is
git-ignored (`scratch/*`), except this README. Do **not** treat anything here
as a durable tool: if a script earns its keep, **promote it** into a tracked
home (e.g. `tests/parity/forensics/` for pool-image decoders, or the relevant
crate) with a proper docstring, then delete the scratch copy.

This is **not** the home for forensics tools. The reusable pool-image /
mirror-leg / space-map decoders now live in
[`tests/parity/forensics/`](../tests/parity/forensics/README.md) — see its
symptom→tool table for incident documentation.

## What is here now (Rust refactoring one-offs, *not* forensics)

| File | Purpose |
| --- | --- |
| `split_mods.py` | One-off script that split a large OxideFS Rust module into smaller files (K7-era refactor). Run once; the result is already committed. |
| `split_compress.sh` | Companion shell driver for `split_mods.py` (compression-module split). One-off. |
| `fix_entropy_callsites.py` | One-off codemod that rewired the X02 "block-entropy" API call-sites after the API changed. One-off; result committed. |
| `commit_msg*.txt` | Draft commit-message bodies kept while writing larger commits. |
| `ox2z_mirror_wedge.txt` | Notes from the z2ox / ox2z mirror-wedge investigation. |
| `zz_probes_20261110.tar.gz` | Archived throwaway probe scripts + artifacts from the 2026-11-10 wedge session. |
| `cbaseline/ cmirror/ lcbintest/ lintrepro/ ms0probe/ p07diag/ parity/ scratch/ zz1110/` | Working directories: captured pool cells, probe outputs, intermediate dumps. Ephemeral — safe to delete once the related incident is closed. |

## Promotion rule (keep this dir honest)

1. Is the script reusable for a *class* of problem, not one incident?
2. Does it read only on-disk bytes (read-only, no live pool)?
3. Can it be given a stable name, docstring, and a tracked home?

If yes to all three → move it to `tests/parity/forensics/` (or the right
crate), add it to that README's catalog, and delete it from here. Otherwise
leave it (or delete it) in `scratch/`.
