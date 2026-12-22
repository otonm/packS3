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

## 2026-12-22: recovery syncs the segment directory first
- **What:** the segment directory is synced before the delete log records which ids are in use.
- **Why:** the crash tests found that a name seen only in the page cache could vanish after the log had recorded its id. The store then refused to open. Fixed in the design, section 5.5.
- **Invariant:** I8.

## 2026-12-22: one lock for the index
- **What:** one `RwLock` for the whole index instead of one per datastore.
- **Why:** there is one writer, and a listing page holds the lock for at most 1001 entries.
- **Invariant:** none.

## 2026-12-22: the probe gate is one crash round
- **What:** one `qm stop` round instead of at least 20. Result on the owner's Unraid: 899 acknowledged records of 1 MiB, 0 missing or damaged; directory sync, locks and reading deleted files work.
- **Why:** the owner's decision; each round is a hard stop of a server in use. A share that ignores syncs would very likely lose the last seconds of data in a single round.
- **Risk:** a rare failure that depends on timing could go unseen. Keep other backups until PBS has verified backups on this store for a while.
- **Invariant:** none, but all of them rely on working syncs.

## 2026-12-22: S3 requests that PBS never sends
- **What:** conditions other than `If-None-Match: *` on uploads, any condition on copies, and `delimiter` in listings get 501. Presigned URLs and form signatures are switched off.
- **Why:** ignoring a condition could overwrite data that the client wanted to keep. The rest is not needed.
- **Invariant:** none.

## 2026-12-22: continuation tokens are the last key in hex
- **What:** the token of a listing page is the last key of the page, written in hex.
- **Why:** it stays valid after that key is deleted, and keys can contain characters that XML cannot.
- **Invariant:** none.

## 2026-12-22: Boost licence allowed
- **What:** `BSL-1.0` added to `deny.toml`. `s3s` needs it through `xxhash-rust`.
- **Why:** it is as permissive as the licences already allowed.
- **Invariant:** none.
