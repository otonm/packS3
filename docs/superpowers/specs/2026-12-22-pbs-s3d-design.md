# pbs-s3d: design (trimmed engine)

Status: **approved by the owner and implemented**. Date: 2026-12-22. Where the program differs, `docs/DECISIONS.md` says how and why.

`PLAN.md` is the base specification. This document changes parts of it. **Where the two differ, this document wins**; anything not mentioned here stays as `PLAN.md` has it. Section numbers such as "P7.4" refer to `PLAN.md`.

Items marked *(proposed)* were chosen by the agent and not yet discussed with the owner.

## 1. Intent

The owner used RustFS as the S3 backend for Proxmox Backup Server. It created many small files, which bogged Unraid down. The replacement should be small, fast, and built for Unraid only.

**Goals, in order**
1. No acknowledged object is lost when the VM stops suddenly.
2. About one file per GiB stored.
3. Throughput limited by the array, not by this program.
4. Little code, memory and CPU; no disk activity when idle.

**Non-goals:** those in P1, plus an `export` command.

**This has failed if** it creates files in proportion to objects, keeps disks spinning when idle, or tells PBS that a chunk exists when it does not.

## 2. Approaches considered

| Approach | Trade-off |
|---|---|
| A. SeaweedFS | No new code, already packs objects into large files. But a general-purpose system with several components, and its S3 durability behaviour was not confirmed |
| B. `PLAN.md` as written | Right safety model, more machinery than needed |
| **C. Trimmed engine (chosen by the owner)** | Same invariants and file layout, fewer parts |

## 3. What is removed

- **Space declarations and segment-local space ids.** Every record stores its full key.
- **256 locks per datastore.** One `RwLock` for the whole index. There is one writer, and a listing page holds the read lock for at most 1001 entries.
- **The `shfs-probe` binary and `probe` crate.** Replaced by `pbs-s3d probe …`, using the server's own file code (`RealFs`).
- **`export`.** `fsck` stays.

## 4. On-disk format (replaces the record and footer parts of P6.2)

Batches, 4 KiB batch alignment, 8-byte record alignment, size limits, `STORE` and the delete log are unchanged.

**Segment header:** as in P6.2, but for compaction outputs it also holds the list of source segment ids, at most 254. The sources are known before copying starts, and the list must survive a damaged footer.

**Record header, 32 bytes**, followed by the key, then the payload:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | magic |
| 4 | 1 | version = 1 |
| 5 | 1 | reserved, zero |
| 6 | 2 | key length |
| 8 | 4 | payload length |
| 12 | 4 | batch number within the segment, from 1 |
| 16 | 4 | modification time, Unix seconds |
| 20 | 4 | offset of this record in the segment |
| 24 | 4 | CRC of the payload |
| 28 | 4 | CRC of bytes 0-27 and the key, seeded with segment id and store UUID |

- The key is `bucket \0 object key`. Whether an object is a chunk follows from its key (P7.2), so there is no record type.
- The key has its own protection, so a damaged payload never puts the key in doubt.
- The stored offset stops a copy of a record inside another object's payload from being mistaken for a real record.

**Footer:** one entry per record (offset, payload length, time, payload CRC, key length, key). One CRC over all of it. The trailer is unchanged.

## 5. Corrections to the algorithms

### 5.1 Operations in one batch (P7.1)

Operations take effect strictly in queue order. The committer resolves each one against the index **plus the changes made earlier in the batch**. A delete followed by a conditional upload of the same chunk therefore stores the chunk again; it does not answer 412.

### 5.2 Early 412 (P8.1)

After discarding the body, look the chunk up again. If it is gone, answer 409 so PBS retries. Without this, a delete that finishes during a slow upload would leave PBS believing the chunk exists.

### 5.3 Damaged chunk header (P7.3) *(proposed)*

`PLAN.md` returns 500 when a record header does not match the index. PBS never marks a chunk bad on a 500, which defeats I7. For chunks, return the bytes at the indexed position with 200, and log and count the damage. Other objects still return 500. An unreadable sector returns 500 in both cases.

### 5.4 Scan (P7.4)

- After an invalid header, search forward in **8-byte** steps, not to the next 4 KiB boundary, so one damaged header does not hide the rest of its batch.
- Zero padding up to the next 4 KiB boundary is normal and is not reported as damage.

### 5.5 Recovery must not trust the page cache

If the process dies but the kernel survives, the new process can read data that never reached the disk. After a failed `fsync`, a later `fsync` may even report success for it. So recovery relies only on what is known to be durable:

- **Earlier batches** of an unsealed segment are durable: batch N+1 is written only after batch N was synced.
- **The final batch** of an unsealed segment is uncertain. Before opening the listener, write its live, valid records again through the normal commit path into a new segment, then mark the originals dead. This costs at most one batch per unclean start.
- **Segment names** may exist only in memory. Sync the segment directory before the delete log records their ids as used. *(Found by the crash tests.)*
- **The delete log** is rewritten and synced before anything is unlinked (P7.4 steps 8 and 9, unchanged).
- **Compaction outputs** follow 5.6.

Adding footers to scanned segments is an optimisation. If it fails, log it and carry on; the segment is scanned again next time.

### 5.6 Compaction commit point (P7.5)

`PLAN.md` switches to the output when its footer is synced. A footer that is readable but not durable could then cause the sources to be unlinked and the output to be lost. The switch moves to the delete log:

```
compactor: create kind-2 segment (header lists the sources), copy live records, write footer and trailer, sync
committer:
  a  for each copied record the index no longer points to at its source: record a delete for the copy; sync
  b  write one delete-log block that retires every source; sync        <- the switch happens here
  c  update the index
then: when no reader holds a source, unlink it and sync the directory
```

- **An output counts only if every source in its header is retired.** Otherwise recovery discards the output and keeps the sources. If an output counts but its footer is damaged, scan it like any other segment and report the damage; never discard it.
- A segment that contains records but has a damaged header cannot be classified. Refuse to start (I8) and leave the file alone.
- These rules replace P7.4 steps 4 (kind 2) and 5.
- At most 254 sources per run, so all retirements fit in one checksummed block and take effect together.
- If writing or syncing the output fails, the committer never performs step b. The sources stay in use.
- An abandoned output must be durably recorded as retired **before** any of its sources is retired or compacted again. Otherwise it would look valid later.
- A segment being compacted is not retired for any other reason, even if all its records die meanwhile.
- If a source has an unreadable sector, abandon the run and exclude that segment until the next start.
- P7.4 step 7 (missing segments) runs before any output is discarded, so a damaged delete log leads to a refusal to start, not to data loss.
- A failure in step a or b follows the delete-log failure rule in P7.1.

I6 now reads: a source is unlinked only after its replacement is sealed and synced and its retirement is synced.

### 5.7 Damaged, unreadable or missing files

Added after the first review of the engine.

- **Unreadable sectors:** the scan treats a block it cannot read as damaged and continues. Only the objects on it are affected: a record with a readable header stays known and returns 500, one without is not found. With more than 256 unreadable blocks in one segment, or an unreadable segment header, refuse to start.
- **A segment with damaged or unreadable parts is never removed for looking empty,** and gets no footer. The disk may work again later.
- **The delete log always exists:** `init` writes the first generation before `STORE`. If no valid block can be read, refuse to start (I8), because nothing else tells which segments should be there. `--accept-missing-segments` overrides this too; deleted objects may then come back.
- **An empty segment** is an interrupted creation only if its id is not below the logged floor. Otherwise refuse to start.
- **A valid trailer** proves that every batch was synced, even if the footer is damaged.
- **`--accept-missing-segments` is final:** if the missing disk returns later, its segments are removed. Say so in the README and the log.

### 5.8 Dead records in memory *(proposed)*

Keep the offsets of dead records per segment, 4 bytes each. This gives the dead-byte counts for compaction and lets the delete log be rewritten without reading old generations.

## 6. Tests added to P9

- **`SimFs` gains `process_crash()`:** the process dies and the kernel survives. Reads still return unsynced data, and pending data stays pending. Blocks lost by a failed sync stay readable until a machine crash, although later syncs succeed.
- **Combined crashes:** for each short scenario, a process crash after every operation, then recovery, then a machine crash after every recovery operation. This is the test that would have caught 5.5 and 5.6.
- The model test includes both crash types.
- Tests named after 5.1 to 5.6, including a counted output with a damaged footer. The I6 test must fail if sources are retired before the output is synced.

## 7. Structure and milestones

Crates: `store`, `s3api`, `server`, `testkit`, as in P5 without `probe`.

Order: **M1, M0, M2, M3 … M10.** The probe needs `RealFs`, so M1 comes first. M2 and M3 may proceed while the owner runs the probe; M4 waits for its result.

- **M0 bench** also compares `/mnt/user` with `/mnt/diskN`, and Unraid's "turbo write" on and off. Stay on `/mnt/user` unless the probe shows lost writes or a clear speed problem.
- **M6** covers `fsck` but not `export`, and tests steps a to c of 5.6.

## 8. Build environment

Nothing is installed on the development machine. All `cargo` commands run in Docker.

- One pinned development image holds the Rust toolchain, the musl target and the cargo tools. A small script in the repository runs a command inside it as the current user, with the source mounted and the caches in named volumes.
- The M7 client test uses a separate Debian trixie container. The release image is `FROM scratch` (P8.7).
- The machine has 2 cores, 8 GB of memory and 12 GB of free disk. Run the short checks locally. Run fuzzing, mutation testing and the 200,000-case model test as scheduled GitHub Actions jobs *(proposed)*.

The `dev` script uses `sudo docker` when the Docker socket is not accessible.

## 9. Known limits

- If the last acknowledged batch before a crash is damaged on disk, it cannot be told apart from an unfinished write, and its damaged records are dropped. They are logged as a warning.
- A chunk on an unreadable sector returns 500, so PBS does not mark it bad by itself.
- P11 applies unchanged: this is not a second copy of the data.

## 10. Left to the builder

Module layout inside the crates, exact error types, log wording, metric names and the footer's byte layout, subject to P0 and P3.
