# pbs-s3d: implementation plan

A small S3 server in Rust whose only client is Proxmox Backup Server (PBS). It packs objects into large append-only segment files so an Unraid array never sees one file per chunk.

This document is the specification. It is written for a coding agent working milestone by milestone.

---

## 0. Rules for the implementing agent

1. Work on **one milestone at a time**, in order. Do not start the next until every acceptance check of the current one passes.
2. **TDD is mandatory.** For each behaviour: write the test, run it, see it fail for the expected reason, write the smallest code that passes, refactor. Commit the failing test and the implementation separately (`test: …`, then `feat: …`).
3. Never weaken, skip or delete a test to get green. If a test contradicts this plan, stop and report it.
4. The **invariants in section 3 outrank everything else**, including performance and the wording of later sections.
5. Do not add S3 features, configuration options or dependencies that are not listed here. If one seems necessary, stop and ask.
6. Items marked **[VERIFY]** are assumptions. Test them before relying on them.
7. Milestones marked **[HUMAN GATE]** need the owner's hardware. Prepare everything, give exact commands, then stop.
8. Look up current crate documentation before using an API. Versions in section 4 were current on 2026-12-22.
9. Record every deviation in `docs/DECISIONS.md` with the date, reason and affected invariant.

Definition of done for every milestone:

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo nextest run --workspace --locked
cargo test --workspace --doc --locked
cargo deny check
```

---

## 1. Context and goals

**Environment**
- Client: PBS 4.2.x, S3 datastore backend.
- Host: Unraid running as a VM on Proxmox. The VM can be stopped without warning.
- Storage: `/mnt/user/<share>`, a FUSE filesystem (`shfs`) that places each file on one array disk. Hard disks with parity. **No SSD cache.**
- Deployment: container. A plugin is out of scope.

**Goals, in priority order**
1. No acknowledged object is lost when the VM stops suddenly.
2. Few files: about one per GiB stored.
3. Throughput limited by the array, not by this program.
4. Low memory and CPU use, and no disk activity when idle.
5. Small attack surface.

**Non-goals:** multipart, range requests, versioning, ACLs, bucket creation, presigned URLs, lifecycle rules, replication, a web UI, other S3 clients, HTTP/2, more than one server instance per store.

---

## 2. What PBS actually sends

Taken from `proxmox-s3-client` 1.4.3 (commit `d3875b94`) and `proxmox-backup` 4.2.16-3 (commit `3658e484`), both at git.proxmox.com. Re-check if PBS has moved on.

### 2.1 Operations

| Operation | Request | Response PBS requires |
|---|---|---|
| HeadBucket | `HEAD /b/` | 200 |
| ListBuckets | `GET /` | 200, XML with **at least one** `<Bucket>` inside `<Buckets>`. An empty `<Buckets/>` fails to parse |
| PutObject | `PUT /b/key`, optional `If-None-Match: *` | 200, **empty body**, `ETag` header. 412 = already exists (treated as success). 409 = client retries |
| GetObject | `GET /b/key` | 200 with `Content-Length`, `Content-Type`, `ETag`, `Last-Modified`. 404 = missing |
| HeadObject | `HEAD /b/key` | As GetObject, no body. PBS 4.2.16 never calls it; implement it anyway |
| CopyObject | `PUT /b/dst` with `x-amz-copy-source: b/src` (no leading slash, percent-encoded) and `x-amz-metadata-directive: REPLACE` | 200, XML with `ETag` and `LastModified` |
| DeleteObject | `DELETE /b/key` | Exactly **204**, also when the key does not exist |
| DeleteObjects | `POST /b/?delete`, XML body | 200, `DeleteResult` XML. Up to 1000 keys; garbage collection sends 100 |
| ListObjectsV2 | `GET /b/?list-type=2&prefix=…&continuation-token=…` | 200, max 1000 keys per page. Each entry needs `Key`, `LastModified`, `ETag`, `Size`. Keep all `<Contents>` elements adjacent |

### 2.2 Behaviour that shapes the design

- **Keys.** The datastore name is the prefix.
  - Chunks: `<store>/.chunks/<first 4 hex>/<64 hex sha256>`, lowercase.
  - Corrupt chunks: the same plus `.<n>.bad`.
  - Everything else: `<store>/.cnt/…`, `<store>/.in-use`, `.s3-client-test`. Keys contain `:` and may contain other characters.
- **Chunks are never overwritten.** They are always sent with `If-None-Match: *`. Metadata is overwritten freely.
- **PBS keeps a local marker for each uploaded chunk** and skips the upload next time. If the server loses an acknowledged chunk, later backups reference data that does not exist. This is why invariant I1 exists.
- **Garbage collection deletes while listing.** A continuation token must stay valid after the key it names is deleted.
- **Corrupt chunks.** On verify, PBS downloads the chunk and checks it. If the content is bad it copies the object to `….bad`, deletes the original, and can upload it again later. If the server answers **5xx instead, PBS only counts an error and never marks the chunk bad**. See I7.
- **Bodies are complete, never chunk-signed.** `x-amz-content-sha256` is always a real SHA-256. `Content-Length` is always present on PUT and POST. `Content-MD5` is sent for non-empty bodies.
- **Signature header** has no spaces: `Credential=…,SignedHeaders=…,Signature=…`. All headers are signed.
- **Retries.** 500, 503, 504 and 429 are retried up to 3 times with 1 s and 3 s backoff. Uploads add an outer loop of 3. Request timeout is 30 minutes, connect timeout 10 seconds.
- **HTTP/1.1 over TLS only.** A self-signed certificate is accepted by SHA-256 fingerprint.
- **DeleteObjects bodies do not XML-escape keys.** Malformed XML gets 400.
- **Sizes.** VM chunks are up to 4 MiB of data plus a 12-byte header (44 bytes when encrypted). A `.fidx` index grows by 32 bytes per 4 MiB of disk image.

### 2.3 Already confirmed

A throwaway in-memory server on `s3s` 0.17.0 with `rustls` was tested with a script that reproduces the request format above. All nine operations returned what section 2.1 requires. A wrong secret gave 403, a tampered body gave 400 and stored nothing, and 2,345 keys were listed over 3 pages while being deleted.

**Not confirmed:** the real Proxmox client crate and a real PBS have not been run against it. That happens in M7 and M10.

---

## 3. Invariants

Every invariant needs at least one test that names it, for example `i1_acked_put_survives_crash`.

- **I1 Durability.** A success reply to PUT, COPY or DELETE is sent only after the data and any new directory entry have been synced.
- **I2 Visibility.** GET, LIST and 412 replies are based only on durable state. A duplicate upload of a chunk still being written waits for that write's outcome.
- **I3 No in-place change.** A 4 KiB block that has been synced is never written again. Files are appended to or unlinked. **Nothing is ever renamed.**
- **I4 Failed sync.** After an `fsync` or write error the file is never written or synced again. The batch fails and the next one uses a new segment.
- **I5 IDs are never reused** for segments or delete-log generations, across restarts.
- **I6 Sources outlive copies.** A compaction source is unlinked only after its replacement is sealed and synced, and its retirement is recorded.
- **I7 Damage is visible to PBS.** A chunk whose checksum fails is returned **as stored**, with 200, plus an error log and a metric. A non-chunk object whose checksum fails returns 500.
- **I8 Fail closed.** The server refuses to start if the store identity file is absent, another instance holds the lock, or a segment is missing without being retired.
- **I9 Bounded resources.** Memory held by request bodies, connections, queue length and open files all have hard limits.
- **I10 Quiet when idle.** With no requests and no pending compaction, there is no disk I/O.
- **I11 No secrets in output.** Keys never appear in logs, errors, `Debug` output or metrics.

---

## 4. Toolchain and dependencies

- Rust stable, pinned in `rust-toolchain.toml` (1.100.1 was current). `s3s` needs at least 1.96. Edition 2024.
- Target: `x86_64-unknown-linux-musl`, static.

| Purpose | Crate | Version |
|---|---|---|
| S3 protocol, SigV4, XML | `s3s` | 0.17 |
| Async runtime | `tokio` | 1.55 |
| HTTP server | `hyper`, `hyper-util` | 1.13, 0.1.22 |
| TLS | `rustls`, `tokio-rustls` (default features off, `ring` provider) | 0.23, 0.26 |
| Certificate creation in `init` | `rcgen` | 0.14 |
| System calls | `rustix` | 1.1 |
| CRC32C | `crc32c` | 0.6 |
| SHA-256 (tests, store tools) | `sha2` | 0.11 |
| Buffers | `bytes` | 1.12 |
| Locks | `parking_lot` | 0.13 |
| Secrets | `secrecy`, `zeroize` | 0.10, 1.9 |
| CLI and config | `clap`, `serde`, `toml` | 4.6, 1, 0.9 |
| Errors | `thiserror` (libraries), `anyhow` (binaries only) | 2, 1 |
| Logging | `tracing`, `tracing-subscriber` | 0.1, 0.3 |
| Allocator (musl's is slow with threads) | `mimalloc` | 0.1 |
| Tests | `proptest`, `tempfile`, `criterion` | 1.12, 3, 0.8 |

Tools: `cargo-nextest`, `cargo-deny`, `cargo-llvm-cov`, `cargo-mutants`, `cargo-fuzz` (nightly, fuzzing only).

Commit `Cargo.lock`. `deny.toml`: fail on advisories, yanked crates, unknown sources and licences outside an allow list.

### 4.1 Lints

Root `Cargo.toml`; every crate sets `lints.workspace = true`:

```toml
[workspace.lints.rust]
unsafe_code = "forbid"
missing_docs = "warn"
unreachable_pub = "warn"
unused_must_use = "deny"

[workspace.lints.clippy]
all = { level = "deny", priority = -1 }
pedantic = { level = "warn", priority = -1 }
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
indexing_slicing = "deny"
as_conversions = "deny"
arithmetic_side_effects = "deny"
await_holding_lock = "deny"
dbg_macro = "deny"
print_stdout = "deny"
print_stderr = "deny"
todo = "deny"
undocumented_unsafe_blocks = "deny"
```

- CI runs with `-D warnings`, so `warn` also fails there.
- Tests may use `unwrap`, `expect`, `panic` and indexing through `clippy.toml` (`allow-unwrap-in-tests = true` and equivalents) or a module-level `#[allow]` in test-only crates.
- CLI binaries may `#[allow(clippy::print_stdout)]` on the one output function.
- Any other `#[allow]` needs a `reason = "…"`.

---

## 5. Architecture

```
crates/
  store/     storage engine. Synchronous. No tokio, no HTTP, no s3s
  s3api/     implements s3s::S3 on top of store; key parsing, limits, error mapping
  server/    binary `pbs-s3d`: config, TLS, listener, signals, admin endpoint, CLI
  probe/     binary `shfs-probe`: tests the real share (M0)
  testkit/   dev only: simulated filesystem, SigV4 client, PBS workload generator
fuzz/        fuzz targets, outside the workspace
```

`store` depends on nothing async so it can be tested deterministically.

### 5.1 Threads

| Threads | Count | Job |
|---|---|---|
| tokio workers | `min(4, cores)` | TLS, HTTP, SHA-256 checks of bodies |
| committer | 1 | **The only writer** of the active segment, the delete log and the index |
| readers | 8 (tokio blocking pool, capped) | `pread` and CRC checks |
| compactor | 1 | Copies live records. Sends its result to the committer, never changes the index itself |

One committer is deliberate. The array is limited by parity, so parallel writers would only add seeks. It also removes races: check-if-exists, append, sync and index update happen in one order on one thread. Parallelism belongs in network, hashing and reads.

Handlers send `Op` values over a bounded channel and await a oneshot reply. **Never block a tokio worker**: use an async-capable sender on the handler side and a blocking receiver on the committer side.

```rust
enum Op {
    Put { key: ObjectKey, body: Bytes, mode: PutMode, reply: Reply<PutOutcome> },
    Delete { keys: Vec<ObjectKey>, reply: Reply<()> },
    FinishCompaction { output: CompactionOutput, reply: Reply<()> },
    Shutdown { reply: Reply<()> },
}
enum PutMode { Replace, IfAbsent }
enum PutOutcome { Stored { etag: ETag }, AlreadyExists }
```

COPY is a read followed by `Put` with `Replace`.

### 5.2 Filesystem abstraction

All disk access goes through a trait so tests can inject crashes and faults:

```rust
trait Vfs: Send + Sync + 'static {
    type File: VfsFile;
    fn create_new(&self, path: &Path) -> io::Result<Self::File>; // O_CREAT|O_EXCL, mode 0600
    fn open_read(&self, path: &Path) -> io::Result<Self::File>;
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntryInfo>>;
    fn unlink(&self, path: &Path) -> io::Result<()>;
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
    fn free_bytes(&self) -> io::Result<u64>;
}
trait VfsFile: Send + Sync {
    fn write_all_vectored_at(&self, bufs: &[&[u8]], offset: u64) -> io::Result<()>;
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    fn sync_all(&self) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
}
```

Implementations: `RealFs` (`rustix`) and `SimFs` (testkit, section 9.1). `RealFs` must handle short writes, `EINTR` and the `IOV_MAX` limit. Do not use `mmap`, `fallocate`, `O_DIRECT` or `rename`.

---

## 6. On-disk format, version 1

All integers little-endian. All CRCs are CRC32C. Encode and decode with explicit byte offsets, not struct casts.

```
/data/STORE                       identity file, one 4 KiB block
/data/segments/<id, 10 digits>.seg
/data/deletes/<generation, 10 digits>.log
```

Directories are created by `init` with mode 0700.

### 6.1 `STORE`
Magic `PBSS3ST1`, format version `u32`, store UUID (16 bytes), creation time `u64`, CRC, zero padding to 4096.

### 6.2 Segment file

```
[segment header, 4 KiB] [batch] [batch] … [footer] [trailer, 4 KiB]
```

**Segment header:** magic `PBSS3SG1`, version `u32`, segment id `u64`, store UUID, kind `u8` (1 normal, 2 compaction output), creation time `u64`, CRC, zero padding.

**Batch:** starts at a 4 KiB boundary. Contains records, each aligned to 8 bytes. Zero-padded to the next 4 KiB boundary, so later writes never touch a synced block (I3).

**Record header, 64 bytes:**

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | magic |
| 4 | 1 | type: 1 chunk, 2 space declaration, 3 keyed object |
| 5 | 1 | version = 1 |
| 6 | 2 | key length |
| 8 | 4 | space id, local to this segment |
| 12 | 4 | payload length |
| 16 | 4 | batch number within this segment, from 1 |
| 20 | 4 | modification time, Unix seconds |
| 24 | 32 | chunk digest; for keyed objects SHA-256 of the key |
| 56 | 4 | CRC of key and payload |
| 60 | 4 | CRC of bytes 0–59, seeded with segment id and store UUID |

Followed by the key bytes, then the payload.

- **Chunk:** no key bytes. Its space identifies bucket and datastore prefix.
- **Space declaration:** key is `bucket \0 prefix`, no payload. Must appear before the first chunk in that segment that uses the id. Segments are therefore self-contained.
- **Keyed object:** key is `bucket \0 object key`.

**Footer**, written when sealing, at the next 4 KiB boundary: space table, chunk entries (digest, space, offset, length, time: 48 bytes each), keyed entries (offset, length, time, CRC, key length, key), and for compaction outputs the list of source segment ids it replaces. CRC over all of it.

**Trailer**, last 4 KiB of the file: magic, footer offset, footer length, entry count, last batch number, CRC.

A segment is **sealed** if and only if trailer and footer are both valid. The footer is an index only; records remain the source of truth.

**Limits:** roll to a new segment before exceeding 1 GiB or 65,536 records. A single record is at most 256 MiB.

### 6.3 Delete log

A sequence of independent 4 KiB blocks. Header (32 bytes): magic `u32`, version `u16`, entry count `u16`, sequence `u64`, id floor `u64`, CRC `u32`, reserved `u32`. Then up to 254 entries of 16 bytes: segment id `u64`, offset `u32`, kind `u8` (1 delete, 2 retire), 3 zero bytes.

- `delete` marks the record at that position dead.
- `retire` marks a whole segment as gone. Kept forever; there is about one per GiB ever retired.
- `id floor` is the lowest segment id that has never been allocated. It enforces I5.
- Entries are idempotent, so reading several generations gives their union.

Rotate when a generation exceeds 64 MiB, and on every start: write a new generation with only the entries still needed, sync file and directory, then unlink older ones.

---

## 7. Algorithms

### 7.1 Commit loop

```
loop:
  first = channel.recv()                       # blocks; no timer, no polling (I10)
  batch = first + everything already queued, up to 32 MiB or 64 ops
  for op in batch, in order:
     Put IfAbsent: key in index or earlier in this batch → AlreadyExists, no write
     Put otherwise: assign position
     Delete:        resolve keys to positions, including puts earlier in this batch
  roll the segment first if the batch does not fit
  write records with one vectored write; sync the segment
  write delete blocks if any (including positions superseded by Replace); sync the log
  update the index
  send all replies
```

- Do not wait for more work to arrive. While one `fsync` runs, the next batch fills by itself.
- `AlreadyExists` replies for a key written in the same batch are sent only after the sync (I2).
- An op larger than 32 MiB forms its own batch.
- For `Replace`, the new record is synced **before** the delete entry for the old one is written. After a crash between the two, recovery may pick either record. Both are correct, because the request was not acknowledged.
- **Creating a segment:** create file, write header, sync file, sync directory, then use it. Allocate ids only on the committer thread, and only after the previous creation is durable. Then append a delete-log block that raises the id floor. If creation fails, record the id as retired.
- Create the active segment on the first write, not at startup.

**Errors (I4):** on any write or sync error, mark the segment poisoned, drop its write handle, fail the affected ops. If the error was `ENOSPC`, retry the batch once in a new segment, because Unraid may pick another disk. After 3 consecutive failed batches switch to read-only.

Two cases need care, because a failed write may still have reached the disk:

- **Failed segment write or sync:** before acknowledging anything else, record delete entries for every position of the failed batch. Otherwise a record the client was told had failed could reappear after a restart, even after its key was deleted.
- **Failed delete-log write or sync:** write the same blocks to a new generation, keeping the old file. If that also fails, switch to read-only. Otherwise the disk may say "deleted" while the index says "exists", and a later duplicate upload would be wrongly answered with 412.

**Read-only** means every PUT, COPY and DELETE returns 503, including uploads of existing chunks. GET and LIST keep working. Health reports failure.

A poisoned segment stays readable for records already in the index. It is indexed by scanning on the next start.

### 7.2 Index

```rust
struct Index {
    buckets: BTreeMap<BucketName, BucketIndex>,          // fixed at startup from config
}
struct BucketIndex {
    spaces: RwLock<BTreeMap<Box<str>, Arc<ChunkSpace>>>, // by datastore prefix
    keyed: RwLock<BTreeMap<Box<str>, KeyedLoc>>,
}
struct ChunkSpace { shards: [RwLock<BTreeMap<[u8; 32], ChunkLoc>>; 256] } // by first digest byte
struct ChunkLoc { segment: u32, offset: u32, len: u32, mtime: u32 }
```

Digest order equals key order, so shards read in sequence are already sorted. Target: at most 100 bytes per chunk, all included.

A key is a chunk only if it matches `<prefix>/.chunks/<4 hex>/<64 lowercase hex>` and the 4 hex digits equal the start of the digest. **Everything else is a keyed object**, including `.bad` keys.

**ETag:** chunks use the first 32 hex digits of the digest; keyed objects use `<crc>-<length>` in hex. PBS treats ETags as opaque.

**Listing:** merge keyed objects and chunk spaces in byte order. The continuation token is the base64url of the last key returned; the next page starts strictly after it, whether or not that key still exists. No disk access.

### 7.3 Reading

1. Look up the position, clone an `Arc` to the segment handle, release the lock.
2. Reserve memory from the read budget.
3. On a blocking thread: read the whole record with one `pread`, check header and CRC.
4. Header does not match the index entry → 500, and log it. CRC of key and payload fails → apply I7.
5. Reply with a single `Bytes`; do not copy the payload.

CopyObject from a corrupt chunk must succeed and copy the stored bytes, otherwise PBS cannot mark it bad. An unreadable sector (`EIO`) returns 500.

Segment handles: LRU cache of 64, closed after 60 s without use so Unraid can stop the array.

### 7.4 Startup and recovery

```
 1 read and check STORE                               → refuse if missing (I8)
 2 take an exclusive lock on STORE                    → refuse if held (I8)
 3 read all delete-log generations; skip invalid blocks, warn if a valid block follows one
 4 for each segment that is not retired, up to 8 in parallel:
      sealed                       → use the footer
      unsealed, kind 2             → mark retired           (its sources still exist)
      unsealed, kind 1             → scan
      invalid header, no records   → mark retired           (crash while creating it)
 5 mark as retired every source listed by a sealed compaction output that is itself not retired
 6 apply deletes; for duplicate keys the highest (segment id, offset) wins, mark losers deleted
 7 floor = max(logged floor, highest segment id + 1)
   every id below the floor must exist or be retired  → refuse otherwise (I8)
 8 write the new delete-log generation with all of the above; sync file and directory
 9 only now unlink retired segments and older generations
10 append footer and trailer to scanned segments, after the end of the file
11 open the listener
```

**Scan:** start after the segment header. Read a record header, check it, check its CRC, move to the next 8-byte boundary. If there is no valid record there, move to the next 4 KiB boundary and continue to the end of the file. Do not stop at the first bad record.

If a header is valid but the CRC of key and payload is not: in the last batch, treat the record as torn and ignore it. In an earlier batch it was synced, so keep it in the index and let I7 apply.

**Torn or damaged?** Batch N+1 is only written after batch N was synced. So if a valid record from a **later** batch follows an invalid area, synced data was damaged: log an error and set the damage metric. Otherwise it is a normal torn tail: log at info level.

Never append new records to a segment from an earlier run.

`--accept-missing-segments` overrides step 7 after a disk loss. It must list the missing ids and record them as retired.

### 7.5 Compaction

**Candidates:** sealed segments with more than 50 % dead bytes, and sealed segments below 256 MiB when at least two exist (short segments left by restarts). Pick sources whose live data fits one output segment. **Each source is always copied completely.**

A segment that is entirely dead: record `retire`, sync, wait for readers, unlink. No copying.

Otherwise:

```
compactor: create kind-2 segment (id from the committer); copy live records, checking CRCs; sync
compactor → committer: FinishCompaction
committer:
  a  for each copied record: if the index no longer points at the source position,
     record a delete for the new position
  b  sync the delete log
  c  write footer with the list of sources, then trailer; sync        ← the switch happens here
  d  record retire for every source; sync the delete log
  e  update the index
then: when no reader holds a source any more, unlink it and sync the directory
```

- The order a → e is part of the specification. Swapping c and d can lose data.
- **If c fails**, the output may or may not be sealed on disk. Record `retire` for the **output**, sync, and keep using the sources. If that also fails, switch to read-only. Without this, a stale output could override newer objects after a restart.
- A record that fails its CRC is copied byte for byte with its original CRC, so the damage stays detectable (I7).
- Run only after 60 s without uploads. Pause between records when an upload arrives. Default limit 40 MB/s.
- Skip if free space is below twice the segment size.
- If interrupted, the output is unsealed and gets discarded on the next start.

### 7.6 Shutdown

On SIGTERM or SIGINT: stop accepting, finish running requests for up to 30 s, commit the queue, seal the active segment, exit 0. A crash at any point during this must be as safe as any other crash.

---

## 8. HTTP, security and configuration

### 8.1 S3 layer

- Implement only the nine operations. `s3s` answers the rest with `NotImplemented`.
- `S3Config`: `expected_region` from config, `put_object_max_size` 256 MiB, `xml_max_body_size` 2 MiB, SigV2 left disabled. Review every other field once and note the choice.
- **Read the upload body to the end of the stream before submitting it.** `s3s` checks SHA-256 as the body is read and reports a mismatch only at the end. Map that error to `BadDigest`.
- Allocate the body buffer once, from `Content-Length`. Reject PUT without it.
- **Early 412:** if the chunk is already durable, read and discard the body without buffering it, then reply 412. Do not reply early and drop the connection.
- Reject keys over 1024 bytes, or containing NUL, with 400. Keys never become file names, so path traversal is not possible; keep it that way.
- Limit listing to 1000 keys even if more are requested.
- Unknown bucket: 404 `NoSuchBucket`.

### 8.2 Limits (I9)

| Limit | Default |
|---|---|
| Upload bodies in memory | 128 MiB, by a byte-weighted semaphore |
| Download bodies in memory | 64 MiB, likewise |
| Connections | 256 |
| TLS handshake | 10 s |
| Request header read | 30 s |
| No body progress | 60 s |
| Commit queue | 256 ops |

An object larger than the whole budget takes the entire budget and runs alone. Reserve memory **before** reading the body. Release it only when the last reference to the buffer is gone.

### 8.3 TLS and credentials

- TLS 1.3 only. ALPN `http/1.1` only.
- `pbs-s3d init` creates the store, a random access key and secret, and a self-signed certificate valid for 10 years. It prints the fingerprint in the colon-separated form PBS expects.
- `init` refuses to run on a directory that is not empty.
- Secrets are read from a file with mode 0600 or stricter; otherwise refuse to start. Never accept them as command-line arguments.
- Hold them in `secrecy` types. Requests without a valid signature are always rejected; there is no anonymous mode.
- Log failed logins with the source address, rate-limited.

### 8.4 Admin endpoint

Plain HTTP on `127.0.0.1:9000`, never on another address: `/healthz` and `/metrics` (Prometheus text). At least: requests by operation and status, commit batch size and duration, sync duration, objects, live and dead bytes, segments, checksum failures, damaged records, read-only state.

### 8.5 Commands

```
pbs-s3d init --config <file>
pbs-s3d serve --config <file> [--accept-missing-segments]
pbs-s3d fsck --config <file>        # read-only: checks every record; exit code 1 on damage
pbs-s3d export --config <file> --to <dir>   # writes objects out as files, for emergencies
pbs-s3d healthcheck                 # for the container health check
```

`export` turns keys into paths and must therefore reject `..`, absolute paths and empty components.

### 8.6 Configuration

```toml
data_dir = "/data"
listen = "0.0.0.0:9443"
region = "us-west-1"          # PBS default when no region is set
buckets = ["pbs"]
credentials_file = "/config/credentials.toml"
tls_cert = "/config/cert.pem"
tls_key = "/config/key.pem"

[limits]
upload_memory = "128MiB"
download_memory = "64MiB"
connections = 256

[compaction]
enabled = true
rate = "40MB"
```

Unknown fields are an error.

### 8.7 Container

- Multi-stage build, final stage `FROM scratch` with only the static binary.
- Run as `99:100` (Unraid's `nobody:users`), read-only root filesystem, all capabilities dropped, `no-new-privileges`, PID limit, 1 GiB memory limit, stop timeout 60 s.
- Mounts: `/data` → `/mnt/user/pbs-s3`, `/config` → appdata.
- Bridge networking by default. Use host networking only if a measurement shows a benefit.
- Provide `docker-compose.yml` and an Unraid template XML.

---

## 9. Test strategy

### 9.1 `SimFs`

The most important test asset. Build it before the engine. It keeps two states: what a running process sees, and what is on disk.

- Writes are pending until the file is synced. New files and unlinks are pending until the directory is synced.
- `crash(seed)` returns a new filesystem in which each pending 4 KiB block was, independently, written, lost, or torn at a 512-byte boundary. Pending directory changes are kept or lost independently.
- Pending blocks may survive **out of order**. A later block may be there while an earlier one is not.
- Fault injection: fail the nth write, sync, create, unlink or directory sync with a chosen error. After a failed sync, each pending block is either on disk or lost, chosen by seed, and the next sync succeeds, as on Linux.
- Counters for every operation, used to test I10 and "listing does no I/O".

`SimFs` needs its own tests: synced data survives every seed, unsynced data is lost for some seeds.

### 9.2 Model test

A `proptest` state machine runs random sequences of put, replace, delete, copy, list, compact, restart and crash against the engine on `SimFs`, and against a `BTreeMap` model.

After a crash, each key must have either its last acknowledged state or the state of an operation that was in flight. Nothing else. Then the engine must accept new writes and survive another crash.

- CI: 2,000 cases. Nightly: 200,000.
- Fault runs: the same machine with random write, sync and create errors. A failed operation may have either outcome until the next acknowledged operation on that key; after that only the acknowledged state is allowed, also across restarts.
- **Crash enumeration:** for a set of short fixed scenarios (put, replace, delete, roll, seal, compaction, log rotation, a failed sync followed by delete, a failed compaction seal, recovery itself), crash after **every** filesystem operation in turn, with 50 seeds each. Crashing during recovery is included.

Save every failing seed as a regression test.

### 9.3 Other tests

- **Golden files:** store bytes of one of each structure. A change to them means a new format version.
- **Fuzzing:** record header, footer, trailer, delete block, segment scan, key parser, continuation token. No panic and no allocation larger than the input justifies.
- **Protocol:** a SigV4 client in `testkit` that reproduces section 2 exactly, including header format and unescaped XML. One test per row of 2.1.
- **Real process:** start `pbs-s3d` on a temporary directory, upload in parallel, `kill -9`, restart, check every acknowledged object. 100 rounds.
- **Mutation testing** on format, recovery and commit code. Every surviving mutant is either killed or explained.
- **Coverage:** at least 90 % of lines in `store`. This is a floor, not a goal.

---

## 10. Milestones

### M0 Probe **[HUMAN GATE]**

`shfs-probe` answers what this plan assumes about `/mnt/user`.

- `collect --listen <addr>`: runs on **another machine**. Records each acknowledged number.
- `write --dir <share> --collector <addr>`: writes numbered, checksummed 1 MiB records in the pattern of 7.1, creating a new file every 64 records. Reports a number only after file sync, and after directory sync for new files.
- `verify --dir <share> --log <collector log>`: lists every acknowledged record that is missing or damaged.
- `caps --dir <share>`: reports whether directory sync, `flock` between two processes, and reading an unlinked open file work.
- `bench --dir <share>`: throughput and sync latency for batches of 1, 4, 16 and 32 MiB, on the share and optionally on `/mnt/diskN`.

Tests first: record format, verifier finds missing, torn and altered records.

**Owner runs:** on a test share, with nothing else writing to the array, start `write`, then `qm stop <Unraid VM>`, start it, run `verify`. At least 20 rounds.

**Gate:** zero missing records → continue. Otherwise **stop**. The fallback is to write to `/mnt/diskN` directly with the program choosing the disk; that needs a changed plan.

`qm stop` does not simulate a power failure of the Proxmox host. Record this in the README.

*M1 to M3 use only `SimFs` and temporary directories, so they may be built while the owner runs the probe.*

### M1 Workspace and `SimFs`
Workspace, lints, CI, `deny.toml`, `Vfs`, `RealFs`, `SimFs`.
**Accept:** the same contract test suite passes for `RealFs` and `SimFs`. `SimFs` crash tests from 9.1 pass.

### M2 Format
Encoding and decoding of all structures in section 6, and the scanner.
**Accept:** round-trip property tests, golden files, any single flipped bit in a record is detected, 10 minutes of fuzzing per target without a finding.

### M3 Engine
Index, commit loop, reads, delete log, recovery, sealing. No compaction, but unlinking of fully dead segments.
**Accept:** tests for I1 to I5 and I7, I8. Model test and crash enumeration pass. Listing 500,000 chunks performs zero `Vfs` operations. A test shows that N uploads queued during one sync share the next sync.

### M4 S3 layer
Nine operations, key parsing, limits, error mapping.
**Accept:** every row of 2.1 and every bullet of 2.2 that concerns the server has a test. A tampered body stores nothing.

### M5 Server
Configuration, `init`, TLS, limits, admin endpoint, shutdown.
**Accept:** `kill -9` test, 100 rounds. Memory stays bounded with 200 parallel uploads. A client that sends one byte per second is disconnected. A connection idle for 10 minutes can still be used or is closed cleanly **[VERIFY how hyper's header timeout treats idle connections]**. Secrets do not appear in captured logs at trace level.

### M6 Compaction
Section 7.5, `fsck`, `export`.
**Accept:** crash enumeration over every step a to e and the unlink. Model test with compaction enabled. Test for I6: replacing step order c/d makes a test fail. Reads during compaction never fail.

### M7 Real Proxmox client
A test that drives the server with `proxmox-s3-client`. The crate is not on crates.io, and its workspace expects Debian packages, so build it in a Debian trixie container with Proxmox's development package repository **[VERIFY repository line and package name]**. Do not patch the crate.
**Accept:** put, duplicate put, get, copy, delete, bulk delete and paged listing succeed. If the crate cannot be built in reasonable time, document why and rely on M10.

### M8 Performance
`pbs-load` in `testkit`: 4 MiB + 12 byte bodies with mixed compressibility, 1 to 16 parallel connections, plus restore and garbage collection patterns.
**Accept**, on the owner's hardware:

| Measure | Target |
|---|---|
| Upload | ≥ 85 % of `shfs-probe bench` at the same batch size |
| Memory | ≤ 64 MiB + 100 bytes per chunk + body memory in use |
| Idle | No disk I/O, CPU below 0.5 % of one core |
| Listing 500,000 chunks | < 5 s in total, no disk I/O |
| Start with 1,000 sealed segments, disks spinning | < 30 s |

These targets are estimates. If one is missed, profile first and report; do not trade away an invariant. Likely causes: SHA-256 without CPU support, extra body copies, small vectored writes, allocator.

### M9 Container and documentation
Image, compose file, Unraid template, README with setup, recovery and limits. Image scan in CI.
**Accept:** starts read-only as `99:100`, health check works, `docker stop` seals the segment and exits 0.

### M10 Acceptance with PBS **[HUMAN GATE]**
Checklist for the owner, on a **new, secondary** datastore:

1. Add the endpoint with `path-style true`, port, fingerprint and keys. Run the S3 check in PBS.
2. Back up one VM and one container. Back up again; the second run uploads little.
3. Verify all, restore the VM, compare.
4. Prune, run garbage collection, confirm that space is released after compaction.
5. `qm stop` the Unraid VM during a backup. Restart. Verify all older snapshots, then run a new backup and verify that too.
6. Damage one chunk on a **copy** of the store. Confirm that PBS marks it bad and a later backup restores it.
7. Keep the old datastore running in parallel for at least 4 weeks.

---

## 11. Operating notes for the README

- Share settings: array only, split any directory, minimum free space at least 2 GiB.
- Set the Unraid VM's CPU type to `host` so SHA-256 can use hardware instructions.
- Virtual disks for Unraid must not use the Proxmox cache mode "Write back (unsafe)".
- After a crash, let Unraid's parity check finish and look at its result. This program cannot repair parity.
- The delete log and `STORE` are small but essential. Losing a disk means losing the segments on it.
- This is not a second copy. Important backups need another target.
- If Unraid is a VM on the Proxmox host being backed up, keep that VM's own backup elsewhere.

---

## 12. Open assumptions

| Assumption | Checked in | If wrong |
|---|---|---|
| `fsync` on `/mnt/user` reaches the disk | M0 | Write to `/mnt/diskN` |
| Directory sync works, or file sync also persists the new name | M0 | As above |
| `flock` works on the share | M0 | Put the lock in `/config` |
| `s3s` accepts the real Proxmox client | M7, M10 | Fix upstream or replace that layer; `store` is unaffected |
| One committer is fast enough | M8 | Tune batch size before adding writers |
| `mimalloc` returns memory after a backup | M8 | Compare with a glibc-based image |
