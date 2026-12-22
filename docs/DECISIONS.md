# Decisions

Deviations from `PLAN.md`, newest last. Where the two differ, this file and the code are right.

## 2026-12-22: a smaller engine
- **What:**
  - Every record stores its full key and its own offset. There are no space ids. The layout is in `crates/store/src/format.rs`.
  - There is no `export` command, and the probe is part of `pbs-s3d` instead of a program of its own.
  - Operations take effect strictly in the order they arrive, also within a batch.
  - A chunk with a damaged header is delivered as it is, like one with damaged content, so that PBS notices.
  - Recovery relies only on what is known to be on the disk. It writes the last batch of an unfinished segment again before serving.
  - Compaction takes effect when one block of the delete log retires all source segments, not when the footer of the output is synced.
- **Why:** less code, and the last two points close gaps in which a crash could have lost data.
- **Invariant:** I1, I6, I7.

## 2026-12-22: starts read-only when the array is full
- **What:** if recovery cannot write because there is no space, the server starts read-only instead of refusing to start.
- **Why:** backups must stay restorable from a full array.
- **Invariant:** I8 still applies to a missing identity file, a held lock and missing segments.

## 2026-12-22: `toml`
- `PLAN.md` lists 0.9. Version 1.2 is used, the current release.

## 2026-12-22: two additions to the `Vfs` traits
- **What:** `Vfs::open_append` and `VfsFile::try_lock`, which section 5.2 of `PLAN.md` does not list.
- **Why:** recovery adds footers to existing segments and locks `STORE`. Both must go through `Vfs` to be testable.
- **Invariant:** I8 (lock). I3 is unaffected: footers go after the end of the file.

## 2026-12-22: recovery syncs the segment directory first
- **What:** the segment directory is synced before the delete log records which ids are in use.
- **Why:** the crash tests found that a name seen only in the page cache could vanish after the log had recorded its id. The store then refused to open. The order was changed.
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

## 2026-12-22: server configuration
- **What:** new options `admin_port`, `limits.header_timeout` and `limits.progress_timeout`; sizes are written as `"128MiB"` only. `init` needs an existing, empty data directory. `toml` 1.2 instead of 0.9.
- **Why:** tests need other ports and short times. A missing data directory can mean that the array is not mounted, so it is not created.
- **Invariant:** none.

## 2026-12-22: secrets without the `secrecy` crate
- **What:** the secret key is held in the `SecretKey` type of `s3s`.
- **Why:** it already hides itself in logs and clears its memory. A second wrapper would add nothing.
- **Invariant:** I11, tested at trace level.

## 2026-12-22: `ring` although `rustls` calls it deprecated
- **What:** the plan's choice stays. `rustls` prefers `aws-lc-rs`, because `ring` has no post-quantum key exchange.
- **Why:** `aws-lc-rs` needs more build tools. Traffic stays in the home network, and Proxmox encrypts backups itself if asked to.
- **Invariant:** none.

## 2026-12-22: slow and idle clients
- **What:** a transfer has to manage 1 KiB/s on average over `progress_timeout`. Idle connections are closed after `header_timeout`, with a proper end of the TLS stream.
- **Why:** "no progress" alone would let a client hold memory with one byte per second. hyper's header timeout also runs between requests, and hyper would then just drop the connection.
- **Invariant:** I9.

## 2026-12-22: metrics
- **What:** requests are counted by HTTP method and status, not by S3 operation. Batch figures are totals.
- **Why:** `s3s` does not tell which operation it ran. Averages follow from the totals.
- **Invariant:** none.

## 2026-12-22: compaction runs on the committer's thread
- **What:** no second thread. The committer copies one record at a time while no changes arrive. Settings: `enabled`, `rate = "40MiB"` (per second) and `idle = 60` (seconds without changes).
- **Why:** nothing can change while a record is copied, so there is nothing to coordinate. An upload waits for one record at most, or for a sync of up to 32 MiB.
- **Invariant:** I6. After a failed or useless attempt it waits for the next change, so an idle store is not touched (I10).

## 2026-12-22: what counts as dead or small
- **What:** a segment is mostly dead, or small (below 256 MiB), by the size of its records without padding, header and footer. Only segments with an intact footer are compacted.
- **Why:** with file sizes, a segment with a few tiny objects would count as mostly dead for ever and be copied again and again.
- **Invariant:** I6. If the footer lists fewer live records than the index has, the segment is left alone.

## 2026-12-22: 64 KiB read buffer for each connection
- **What:** hyper's default of about 400 KiB is lowered.
- **Why:** these buffers come on top of `upload_memory`. A test with 200 uploads grew by 81 MiB with a limit of 16 MiB. Now it grows by about 20 MiB.
- **Invariant:** I9.

## 2026-12-22: compaction ends the segment in use
- **What:** the segment in use is sealed before an output is created. This costs one more small segment, which the next run merges.
- **Why:** newer data then always has a higher segment number than the output. Before, a damaged entry in the delete log could bring back an older version of a replaced object after a compaction.
- **Invariant:** I6, and the rule that the highest position wins.

## 2026-12-22: `fsck` tells damage from unfinished writes
- **What:** an invalid end of the delete log or of a segment is listed, but does not count as a problem.
- **Why:** it looks the same after a normal crash. Damage anywhere else is certain and gives exit code 1.
- **Invariant:** I7.

## 2026-12-22: no `mimalloc`
- **What:** the allocator of the C library is used, against the plan.
- **Why:** measured with `pbs-load`. For chunks of 4 MiB the speed was the same within the noise, with 33 to 38 MiB of memory at most instead of 59 to 95. For objects of 500 bytes `mimalloc` was about 15 % faster, but at 20,000 objects per second, which PBS never sends.
- **Invariant:** I9.

## 2026-12-22: no image scanner
- **What:** `cargo deny` checks the dependencies for known vulnerabilities on every change and every night, instead of an image scanner.
- **Why:** the image contains one static program and nothing else. Scanners look for packages, and there are none.
- **Invariant:** none.

## 2026-12-22: the image is published on GitHub
- **What:** every push to `main` that passes all checks publishes `ghcr.io/otonm/pbs-s3d`, as `latest` and with the commit. The published image is the one that was tested.
- **Why:** the owner asked for it. While the image is private, Unraid has to log in. Its visibility is set on GitHub, separately from the repository.
- **Invariant:** none.
