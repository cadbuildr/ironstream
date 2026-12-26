# Kernel audit

Builds a folder of designs (one Foundation DAG per `<id>.json`) and measures
every result, to find shapes the kernel gets wrong without saying so.

What must hold with no reference kernel:

- `torn` is 0: the surface is closed (sheets excepted).
- the `tilt` leg gives the same volume, area and faces as the `iron` leg:
  turning a design changes nothing about it. (A design whose edges are picked
  with world-aligned boxes may differ: the boxes do not turn with it.)

```bash
cargo build --release -p ironstream-dag --example audit_part
python tools/audit/run.py iron parts before.jsonl 4 25     # <leg> <parts> <out> <jobs> <seconds>
python tools/audit/run.py tilt parts before-tilt.jsonl 4 25
# change the kernel, build, run again into after.jsonl, then:
python tools/audit/ab.py before.jsonl after.jsonl          # what broke, what got fixed, what moved
python tools/audit/first_bad.py <audit_part> parts <id>    # the operation that opens a surface
python tools/audit/first_diff.py <audit_part> parts <id>   # the operation that depends on the placement
```

Reference legs, for a shape that moved: `occt` (needs `AUDIT_MONOREPO`, a
monorepo checkout with its packages installed) and `sc` (`AUDIT_PYTHON`, a
Python with `cadbuildr-castcraft`). Neither is always right: a build of theirs
that is torn or reports an error says nothing, and OpenCascade can lose a body.
Where they disagree, add the operations up one by one.

`crates/ironstream-dag/tests/sound.rs` runs the same rules in CI on generated
outlines and on the crate's fixtures.
