# Decisions

Deviations from `PLAN.md` and the design in `docs/superpowers/specs/`, newest last.

## 2026-12-22: starts read-only when the array is full
- **What:** if recovery cannot write because there is no space, the server starts read-only instead of refusing to start.
- **Why:** backups must stay restorable from a full array.
- **Invariant:** I8 still applies to a missing identity file, a held lock and missing segments.

## 2026-12-22: `toml`
- `PLAN.md` lists 0.9. The current release is 1.2. The version is settled when configuration is written (Task 9).

## 2026-12-22: two additions to the `Vfs` traits
- **What:** `Vfs::open_append` and `VfsFile::try_lock`, which section 5.2 of `PLAN.md` does not list.
- **Why:** recovery adds footers to existing segments and locks `STORE`. Both must go through `Vfs` to be testable.
- **Invariant:** I8 (lock). I3 is unaffected: footers go after the end of the file.
