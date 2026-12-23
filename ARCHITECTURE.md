# Architecture of packS3

packS3 is a single-process S3 server for backups. It implements the part of S3 that Proxmox Backup Server (PBS) and Home Assistant use, and stores objects in large append-only files.

This document describes how it is built and why. For installation and use, see [README.md](README.md).

**Contents**

1. [Goals and constraints](#1-goals-and-constraints)
2. [Overview](#2-overview)
3. [Data on disk](#3-data-on-disk)
4. [The storage engine](#4-the-storage-engine)
5. [Starting and crash recovery](#5-starting-and-crash-recovery)
6. [Compaction](#6-compaction)
7. [The S3 layer](#7-the-s3-layer)
8. [The server program](#8-the-server-program)
9. [Concurrency and limits](#9-concurrency-and-limits)
10. [Failures and what happens](#10-failures-and-what-happens)
11. [Security](#11-security)
12. [Tests](#12-tests)
13. [Build and delivery](#13-build-and-delivery)
14. [Known limits](#14-known-limits)

## 1. Goals and constraints

PBS splits backups into many small chunks, each an object named after its SHA-256 digest. A file per chunk is slow on an Unraid array. These requirements shaped the design:

| Requirement | Consequence |
|---|---|
| Many small objects on slow disks | Objects are packed into segment files of up to 1 GiB, and one sync covers a whole batch |
| A confirmed upload must survive a power failure | A reply is sent only after `fsync` |
| Never trust data that might not be on disk | After a crash, the last batch is written again before it counts |
| One disk of the array can be missing | The store knows which segments should exist, and refuses to start without them |
| Disks should be able to sleep | Lookups and listings use memory only, idle files are closed, and an idle store does no I/O |
| PBS and Home Assistant only | Every other S3 feature is refused, which keeps the server small |

## 2. Overview

The Cargo workspace has four crates:

| Crate | Purpose | Depends on |
|---|---|---|
| [`store`](crates/store/src) | Storage engine: file formats, index, commits, recovery, compaction, checking. Knows nothing about HTTP or S3. | – |
| [`s3api`](crates/s3api/src) | S3 operations on top of `store`, using the `s3s` library for the protocol and signatures. Uploads in parts. | `store` |
| [`server`](crates/server/src) | The program `packs3`: command line, configuration, TLS, connections, web page, health and metrics | `s3api`, `store` |
| [`testkit`](crates/testkit/src) | Test support: simulated filesystem, S3 client, load tool `pbs-load` | `store` |

```text
 PBS, Home Assistant          Browser              Docker healthcheck
        | HTTPS :9443            | HTTP :9080             | HTTP 127.0.0.1:9000
        v                        v                        v
+---------------------------------------------------------------------+
| server    TLS, connections  |  web page, settings  |  health, metrics|
+--------------+-----------------------+---------------------+--------+
               v                       |                     |
+----------------------------------+   |                     |
| s3api                            |   |                     |
|   s3s: protocol, signatures      |   |                     |
|   Api: operations                |   |                     |
|   Objects: large objects, limits |<--+ usage               |
+------+--------------------+------+   |                     |
       | changes            | reads    | numbers             |
       v                    v          v                     v
+---------------------------------------------------------------------+
| store                                                               |
|   queue --> committer thread          Reader, on any thread         |
|             (Engine)                    |                           |
|                |  \----> index in memory <----/  |                  |
|                v                                 v                  |
|           Vfs (RealFs, or SimFs in tests)                           |
+---------------------------------------------------------------------+
                v
        /data: STORE, segments/, deletes/
```

The central rule is that **only one thread changes the store**, the committer. Everything else either reads or puts operations into its queue.

## 3. Data on disk

```text
/data
├── STORE                    identity of the store, also the lock file
├── segments/
│   ├── 0000000001.seg       objects
│   └── ...
└── deletes/
    └── 0000000001.log       delete log: what is dead, which segments are gone

/config
├── config.toml              settings
├── credentials.toml         a key for each bucket, mode 0600
├── cert.pem                 certificate, mode 0644
└── key.pem                  its private key, mode 0600
```

The `/config` paths of the last three are set in `config.toml`.

The formats are defined in [`format.rs`](crates/store/src/format.rs) and [`deletelog.rs`](crates/store/src/deletelog.rs). All numbers are little-endian, checksums are CRC32C, and the unit of alignment is a block of 4096 bytes. Decoders return nothing for anything that is not exactly right, and never panic.

### Common block

`STORE`, the segment header and the trailer share a layout. Each is one block, filled up with zeros.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | Magic: `PBSS3ST1` (`STORE`), `PBSS3SG1` (segment header) or `PBSS3TR1` (trailer) |
| 8 | 4 | Checksum of the rest of the block |
| 12 | 4 | Format version, 1 |
| 16 | | Fields |

| Block | Fields, in order |
|---|---|
| `STORE` | store UUID (16 bytes), creation time (u64) |
| Segment header | segment id (u64), store UUID (16), creation time (u64), kind (u32: 1 normal, 2 compacted), number of sources (u32), source ids (u64 each) |
| Trailer | footer offset (u64), footer length (u64), number of records (u32), last batch (u32) |

### Segments

```text
+--------+---------------------+---------------------+-----+--------+---------+
| header | batch 1             | batch 2             | ... | footer | trailer |
| 4 KiB  | record record  pad  | record  pad         |     |        | 4 KiB   |
+--------+---------------------+---------------------+-----+--------+---------+
         ^ block boundary      ^ block boundary            ^ written when sealed
```

A record is a header, the stored key (`bucket`, a NUL byte, `key`) and the payload. Records start at multiples of 8 bytes, and batches at block boundaries. A block that was synced is therefore never written again, so a torn write cannot damage confirmed data.

| Offset | Size | Field of the record header |
|---|---|---|
| 0 | 4 | Magic `PS3R` |
| 4 | 2 | Version 1, then 0 |
| 6 | 2 | Length of the stored key |
| 8 | 4 | Length of the payload, at most 256 MiB |
| 12 | 4 | Batch number within the segment |
| 16 | 4 | Modification time, Unix seconds |
| 20 | 4 | Offset of this record in the segment |
| 24 | 4 | Checksum of the payload |
| 28 | 4 | Checksum of the header and key |

- **Seeded checksums.** The checksums of record headers, footers and trailers start from a seed made of the store UUID and segment id. Together with the record's own offset, this keeps bytes from elsewhere from looking valid, such as a segment image that was itself backed up.
- **Unseeded payload checksum.** It stays the same when compaction copies a record, so damage remains visible in the copy.
- **Footer.** Magic `PBSS3FT1`, a count, then offset, payload length, modification time, payload checksum and key of every record, and a checksum. It only saves time: without it, the records are found by scanning.
- **Trailer.** It is only written once every batch in the segment was synced, so its presence proves that all of them are durable.

### Delete log

Records are never changed in place. The delete log says which of them no longer count. It is a sequence of 4 KiB blocks, each valid on its own:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | Magic `PS3D` |
| 4 | 2 | Version 1 |
| 6 | 2 | Number of entries, at most 254 |
| 8 | 8 | Sequence number of the block |
| 16 | 8 | Floor: every segment id from here on has never been used |
| 24 | 4 | Checksum of the whole block except this field |
| 28 | 4 | Reserved, 0 |
| 32 | 16 each | Entries: segment (u64), offset (u32), kind (u32) |

There are two kinds of entry: `Delete` (1) for a dead record and `Retire` (2) for a segment that is gone or may go. Entries are facts that never become untrue, because segment ids are not reused. Their order does not matter, and reading several log files simply combines them.

The floor makes a **missing disk** detectable. Every id below it must either have a file or be retired. Otherwise a segment is missing.

When the log has grown by 64 MiB, it is rewritten as a new file (a *generation*) with everything that still matters. The older files are removed only after the new one is durable.

## 4. The storage engine

| File in `crates/store/src` | Content |
|---|---|
| [`store.rs`](crates/store/src/store.rs) | `Store`: queue, committer thread, batching |
| [`commit.rs`](crates/store/src/commit.rs) | `Engine`: all changes to the disk |
| [`read.rs`](crates/store/src/read.rs) | `Reader`, state shared with the committer, open files, statistics |
| [`index.rs`](crates/store/src/index.rs) | Map from keys to positions, listing |
| [`key.rs`](crates/store/src/key.rs) | `ObjectKey`, recognising PBS chunks |
| [`segment.rs`](crates/store/src/segment.rs) | Creating, sealing and loading segment files |
| [`scan.rs`](crates/store/src/scan.rs) | Finding records without a footer |
| [`recovery.rs`](crates/store/src/recovery.rs) | Creating and opening a store |
| [`compact.rs`](crates/store/src/compact.rs) | Compaction |
| [`fsck.rs`](crates/store/src/fsck.rs) | Checking without changing anything |
| [`vfs.rs`](crates/store/src/vfs.rs), [`realfs.rs`](crates/store/src/realfs.rs) | Filesystem interface and its real implementation |

### Index

All live objects are in memory, in ordered maps per bucket behind a read-write lock:

- **Chunks:** keys of the form `<datastore>/.chunks/<4 hex>/<64 hex>` are stored as a 32-byte digest in a map per datastore. This takes at most 100 bytes per chunk, which a test checks.
- **Everything else** is stored with its full key and payload checksum.

Both hold the position (segment, offset), length and modification time. A listing merges these sorted maps and does no disk I/O.

ETags are derived and not stored. A chunk gets the first 16 bytes of its digest in hex. Any other object gets `<checksum>-<length>`, both in hex.

### Writing

```text
request --> queue (256) --> batch --> plan --> write + fsync segment
                                                      |
        reply <-- update index <-- append + fsync delete log (if something died)
```

1. **Batch.** The committer takes the first operation and adds others that are already waiting, up to 64 operations or 32 MiB. It never waits for more. Under load, many uploads share one sync.
2. **Plan.** Operations are evaluated strictly in order against the index and the earlier changes in the batch. This decides conditional uploads and finds the records that die. If less than three segments' worth of space (3 GiB) is free, new objects are refused here.
3. **Write records** at the end of the current segment, with one vectored write and one `fsync`. A new segment is started first if the batch would exceed 1 GiB or 65,536 records.
4. **Write the delete log** if records died. It always comes second. After a crash in between, either version is right, because nothing was confirmed yet.
5. **Update the index**, which makes the changes visible.
6. **Reply** to all operations in the batch.
7. **Maintain:** retire segments without live records, remove their files, and rewrite the delete log if it is too long. No reply waits for this.

A new segment gets a durable name and header first. Then a log block records the new floor, and only then are records written.

### Reading

`Reader` works on any thread, beside the committer. It looks up the position, reads the whole record in one go, and checks header, key and payload checksum.

- **A damaged chunk is returned as it is stored.** PBS knows the digest, notices the damage and uploads the chunk again. Any other damaged object is an error.
- **Files:** up to 64 segment files stay open. The server closes those not read for a minute. A segment that is being read is not removed until the read ends.
- **Races with compaction:** if a file vanished between lookup and read, the lookup is repeated. By then the index has the new position.

### Filesystem interface

The engine accesses the disk only through the traits `Vfs` and `VfsFile`. `RealFs` implements them with direct system calls through `rustix`. `SimFs` in `testkit` simulates crashes and faults. This is what makes the crash tests in [section 12](#12-tests) possible.

## 5. Starting and crash recovery

`Engine::open` in [`recovery.rs`](crates/store/src/recovery.rs) does the following:

1. **Read and lock `STORE`.** The lock (`flock`) keeps a second instance out. If a newer version wrote the store, refuse to start and say so.
2. **Read all delete logs.** If no block is valid, refuse to start.
3. **Compare segments with the log.** If one is missing, refuse to start. `--accept-missing-segments` overrides this check and the previous one, and retires the missing segments for good.
4. **Load segments** in groups of 8 threads and fill the index. Segments come in ascending order, so the later version of a key wins.
5. **Write a new delete log** with everything known. If that fails, for example because the array is full, the store starts read-only.
6. **Settle the last batch** of segments that were not sealed, as described below.
7. **Add footers** to segments that had to be scanned.
8. **Maintain**, as after every batch.

### How a segment is loaded

| State | Result |
|---|---|
| Footer and trailer are intact | Take the records from the footer. Payloads are not read. |
| Not sealed, or the footer is damaged | Scan the whole segment, checking every payload |
| Compacted, but not all sources are retired | Discard: the compaction never finished |
| Invalid header, no records, id not below the floor | Discard: creation was interrupted |
| Invalid header otherwise, or from another store | Refuse to start |

A scan tells an interrupted write from damage. A batch is only written once the previous one was synced. A hole before the last batch is therefore damage, while a hole in the last batch is normal after a crash. Blocks that the disk cannot read count as zeros. With more than 256 of them, starting fails, because the disk has a bigger problem.

### The last batch

If only the process died, records of the last batch may be readable from the page cache without being on disk. Serving them could confirm data that a later power failure removes. They are therefore *uncertain*. They are written again as a new batch, and only then do their old copies and older versions die. If they cannot be written, they are served from where they are, and the store is read-only.

### Checking

`fsck` reuses the same loading code but writes nothing, so it also works on a read-only mount. It reads every live record. It separates certain damage from an unfinished end, which is normal after a crash.

## 6. Compaction

Deleting only marks records as dead. Compaction frees the space by copying live records from old segments into a new one. It runs on the committer thread, in small steps, after a minute without changes.

**Choosing sources.** Candidates are closed, undamaged segments that are mostly dead or hold less than 256 MiB of records. Those with the least live data are taken first, as many as fit into one new segment, at most 254. A single segment is only compacted if it is mostly dead. At least 2 GiB must be free.

**Steps:**

1. Seal the current segment, so that later uploads get higher ids than the output and win over it.
2. Create the output segment. Its header lists the sources.
3. Copy one live record per step, limited to 40 MiB/s, and sync every 32 MiB. An upload interrupts this between two records, and copying resumes after the next quiet minute.
4. Seal the output.
5. Record as dead whatever was changed or deleted since it was copied.
6. **Retire all sources in one log block.** From this moment the output counts.
7. Point the index to the new positions and remove the old files.

Step 6 is the commit point. All 254 possible entries fit into one block, whose checksum makes it valid as a whole or not at all. Before it, a crash discards the output. After it, the sources are gone.

If a source cannot be read, the output is given up and that source is left alone until the next start. Damaged records are copied as they are. After a failure or when nothing is left to do, compaction rests until the next change, so an idle store does not wake the disks.

## 7. The S3 layer

| File in `crates/s3api/src` | Content |
|---|---|
| [`lib.rs`](crates/s3api/src/lib.rs) | Builds and configures the `s3s` service |
| [`ops.rs`](crates/s3api/src/ops.rs) | The operations |
| [`large.rs`](crates/s3api/src/large.rs) | `Objects`: all changes, and objects uploaded in parts |
| [`access.rs`](crates/s3api/src/access.rs) | Which key opens which bucket |
| [`limits.rs`](crates/s3api/src/limits.rs) | Memory and queue budgets |
| [`error.rs`](crates/s3api/src/error.rs) | Store errors as S3 errors |

### Operations

| Operation | Notes |
|---|---|
| `ListBuckets`, `HeadBucket` | `ListBuckets` shows only the buckets of the key |
| `PutObject` | Up to 256 MiB. Supports `If-None-Match: *`, no other condition. |
| `GetObject`, `HeadObject` | Always the whole object. Ranges are ignored. |
| `CopyObject` | Not for objects uploaded in parts, no conditions |
| `DeleteObject`, `DeleteObjects` | Up to 1000 keys per request |
| `ListObjectsV2` | Up to 1000 keys per page, no delimiter |
| `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload`, `AbortMultipartUpload` | Up to 10,000 parts of up to 256 MiB |

Buckets exist because the configuration names them. No S3 request creates or deletes one.

**Removing a bucket** on the web page deletes its data. Saving moves its name to `deleted_buckets` in `config.toml`. The restart then deletes its objects, unfinished uploads and key before anything listens, and clears the entry last, so a crash only repeats this. The page must name the buckets that it deletes, so an outdated page cannot delete one that it does not know. A bucket that is only missing from the file, for example because an older copy was restored, keeps its data and key. A bucket in `buckets` is never deleted.

Some details that PBS depends on:

- **Uploading a chunk that exists** answers 412, after the body was read to the end. An earlier reply would break the connection. If the chunk was deleted meanwhile, the answer is 409, so that PBS tries again and does not rely on a chunk that is gone.
- **Uploads are checked before they are stored.** The body is held in memory until its length and checksum are known to be right.
- **Continuation tokens** are the last key of a page in hex. That key may be deleted in the meantime.
- **Errors:** PBS retries 500 and 503. A read-only or closing store answers `ServiceUnavailable`, a full queue `SlowDown`, and damage or an I/O error `InternalError`.

### Objects uploaded in parts

A record holds at most 256 MiB, but a Home Assistant backup can be larger. Such an object consists of parts, which are ordinary objects in the hidden bucket `+large`. This is not a valid bucket name, so no request can reach it.

| Key in `+large` | Content |
|---|---|
| `upload/<id>/<bucket>/<key>` | An unfinished upload. Empty. |
| `part/<id>/<number>` | A part |
| `large/<bucket>/<key>` | A finished object: JSON with the upload id, and number and size of each part |

The storage engine knows nothing about this. Parts get its checksums, crash safety and compaction without extra code.

The ETag of such an object is `<upload id>-<number of parts>`, so it differs for every upload.

- **Completing** checks numbers and ETags of the parts, then writes the `large/` entry. This single write makes the object visible, completely or not at all. The rest is tidying up. Repeating a completed request returns the same ETag.
- **Precedence:** a large object wins over an ordinary one with the same key. When one replaces the other, the new one is durable before the old one is removed.
- **Lookup:** all `large/` entries are read into memory at the start.
- **Downloading** reads and checks one part after the other. If one is damaged, the stream ends early, so the client notices.
- **Clean-up** runs at the start and every hour. It removes parts that belong to nothing, and uploads without a new part for 24 hours. If any `large/` entry cannot be read, nothing is removed, because its parts may still be needed.

Changes to large objects hold a lock exclusively, and other changes share it. Changes with several steps run in a task of their own, so a client that disconnects cannot stop them halfway.

## 8. The server program

| File in `crates/server/src` | Content |
|---|---|
| [`main.rs`](crates/server/src/main.rs) | Command line, logging, switching from root to another user, restart |
| [`serve.rs`](crates/server/src/serve.rs) | Startup, S3 connections, shutdown, background tasks |
| [`config.rs`](crates/server/src/config.rs), [`default.toml`](crates/server/src/default.toml) | Settings and keys |
| [`init.rs`](crates/server/src/init.rs) | First start, new folders, certificates |
| [`web.rs`](crates/server/src/web.rs), [`web.html`](crates/server/src/web.html) | Web page |
| [`admin.rs`](crates/server/src/admin.rs) | Health and metrics |
| [`progress.rs`](crates/server/src/progress.rs) | Disconnecting slow clients |

### Commands

| Command | Purpose |
|---|---|
| `packs3 serve` | Runs the server. This is the container's default. |
| `packs3 init` | Creates a store, keys and certificate, and prints the keys. Needs an existing `config.toml`. |
| `packs3 fsck` | Checks all data of a store that is not in use |
| `packs3 healthcheck` | Asks a running server whether it works. `--config` tells it the port. |

### Life of the process

**First start.** If neither data nor keys exist, `serve` creates the store and a self-signed certificate valid for ten years. There are no buckets until the user adds them on the web page, which also creates their keys. If only one of the two exists, it creates nothing, because a disk may be missing. The same applies if the data directory contains anything else. The error says what was found and what is missing. The program never creates the data directory itself, for the same reason. Docker does if it is missing, but then the keys without data stop the start. If creating fails halfway, what was created is removed.

**Start.** If started as root in the container, give new folders to 99:100 and go on as that user, see [Security](#11-security). Load settings and keys, add keys for new buckets, load the certificate, open the store, read the list of large objects, delete the data of removed buckets, then listen on three ports. Nothing listens before the store is ready.

**Stop.** On `SIGTERM` or `SIGINT`, the server accepts no more connections and gives running requests 30 seconds. Then the committer finishes its queue and seals the current segment.

**Restart.** After settings are saved, the process stops as above and replaces itself with `exec`. The process id stays the same, so the container keeps running.

### Ports

| Default | Protocol | Purpose |
|---|---|---|
| 9443 | HTTPS | S3. TLS 1.3 and HTTP/1.1 only. |
| 9080 | HTTP | Web page |
| 9000, on 127.0.0.1 | HTTP | `/healthz` and `/metrics` (Prometheus format). Not reachable from outside the container. |

`/healthz` answers 503 if the store is read-only.

### Web page

One HTML file without external resources, compiled into the program.

| Request | Purpose |
|---|---|
| `GET /`, `GET /icon.svg` | The page and its icon |
| `GET /api/state` | Keys, fingerprint, usage, status and settings as JSON |
| `GET /cert.pem` | The certificate |
| `POST /api/settings` | Saves settings, then restarts. Removed buckets have to be named in `delete`. |
| `POST /api/certificate` | Creates a certificate for the given names, then restarts. The private key stays. |
| `POST /api/key` | Gives the named bucket a new key, then restarts |

Settings are checked as a whole before they are saved, so a wrong value cannot prevent the next start. Files are replaced by writing a new one, syncing and renaming it.

### Settings

`data_dir`, `listen`, `buckets`, `credentials_file`, `tls_cert` and `tls_key` are required. Unknown settings are an error. The rest have defaults:

| Setting | Default | On the web page |
|---|---|---|
| `web_listen` | `0.0.0.0:9080` | no |
| `admin_port` | 9000 | no |
| `region` | `us-west-1` | yes |
| `limits.upload_memory` | 128 MiB | yes |
| `limits.download_memory` | 64 MiB | yes |
| `limits.connections` | 256 | yes |
| `limits.header_timeout` | 30 s | yes |
| `limits.progress_timeout` | 60 s | yes |
| `compaction.enabled` | on | yes |
| `compaction.rate` | 40 MiB/s | yes |
| `compaction.idle` | 60 s | yes |

`buckets` can also be changed on the web page. It may be empty. Removing a bucket there deletes its data and key, see [The S3 layer](#7-the-s3-layer). The server keeps the names of buckets that it still has to delete in `deleted_buckets`.

The log level is not in the file. `--log-level` or the variable `PACKS3_LOG_LEVEL` sets it, by default to `info`. With `debug`, the log also shows the settings, every request and connection errors.

## 9. Concurrency and limits

| Threads | Work |
|---|---|
| Up to 4 Tokio workers | Network, TLS, requests |
| Up to 8 blocking threads | Reading objects, statistics for the web page |
| 1 committer | All changes and compaction |
| Up to 8 while starting | Loading segments |

**Backpressure.** Requests wait and are not refused:

- An upload reserves its size from `upload_memory` before its body is read. The reservation ends when the data is on disk.
- A download or copy reserves its size from `download_memory` until the data is sent or stored.
- A request larger than the budget takes all of it and runs alone. A 256 MiB object can therefore use more memory than configured.
- Chunks with a signature of their own are checked before they count as received. Each connection can hold one of up to 1 MiB in addition; larger ones are refused.
- Changes take one of 256 slots, one for each place in the committer's queue.
- Connections above the limit wait in the listener's queue.

**Slow clients** are disconnected if they move less than 1 KiB/s on average over `progress_timeout`. Only the time spent waiting for the client counts, not the time spent waiting for disks. A TLS handshake has 10 seconds.

**Shared state:**

| State | Protection |
|---|---|
| Index | Read-write lock. The committer writes, everybody reads. |
| Open files, statistics | A mutex each |
| Read-only flag | Atomic |
| Map of large objects | Mutex, plus the read-write lock that orders changes |

No file is read or written while the index is locked.

## 10. Failures and what happens

The rule is to never confirm what is not on disk, and to stop writing if the disk may contradict the index.

| Failure | Reaction |
|---|---|
| Writing or syncing a segment fails | The upload fails. The segment is abandoned and never written again, because a later successful sync proves nothing about lost data. Its new records are marked dead. |
| Less than 3 GiB left | New objects are refused with 503. Deleting and compaction still work, so that the store can make room. |
| No space left anyway | One more try in a new segment, which Unraid may place on another disk |
| Three failed batches in a row | Read-only until the next start |
| Writing the delete log fails | Start a new log file with the same entries. If that fails too, read-only. |
| Sealing fails | Harmless: the next start scans the segment |
| Crash or power failure | [Recovery](#5-starting-and-crash-recovery) at the next start |
| Unreadable sector | Only the objects on it are lost. The segment is excluded from removal and compaction. |
| Missing disk | The server refuses to start |
| Damaged chunk | Returned as stored and counted. PBS replaces it. |
| Another damaged object | The request fails |

A read-only store still serves downloads and listings.

## 11. Security

- **S3 requests** need a valid AWS Signature Version 4 for the configured region. Presigned URLs and form uploads are switched off.
- **Each bucket has its own key**, which opens nothing else. This also holds for the source of a copy.
- **TLS:** PBS checks the certificate's fingerprint. Home Assistant checks the certificate and address.
- **Secrets on disk:** the server refuses to start if other users can read the keys or the private key.
- **Logs** never contain secret keys. Messages about refused requests are limited to one per second, so nobody can fill the log.
- **The web page has no login**, by design. Everybody in the network can read the keys and delete buckets. Two checks keep websites out:
  - It only answers when opened by IP address, a local name or a Tailscale name (`.ts.net`). This stops DNS rebinding.
  - Changes need an `Origin` that matches the host, and a JSON content type. This stops requests forged by other sites.
- **Container:** read-only root filesystem, no privilege escalation, and limits on processes and memory. The program runs as user 99:100 without capabilities. The template starts it as root with only `CHOWN`, `SETUID` and `SETGID`, because Docker creates missing folders for root. It gives `/config` and `/data` to 99:100 if they are empty and belong to root, then replaces itself by a process of that user (`PACKS3_USER`), before it opens the store or a port. Started as 99:100, it skips this.
- **Code:** `unsafe` is forbidden in the workspace. Clippy denies panics, unchecked arithmetic, indexing and `as` conversions outside of tests.

## 12. Tests

The most important tool is `SimFs`, an in-memory filesystem in [`simfs.rs`](crates/testkit/src/simfs.rs). It keeps what a process sees apart from what is on disk. At a simulated crash, unsynced blocks survive, vanish or tear at sector boundaries, depending on a seed. It can also fail chosen operations and stop the disk after any number of them. Contract tests check that it behaves like the real filesystem.

| Tests | What they check |
|---|---|
| [`crash_enumeration.rs`](crates/store/tests/crash_enumeration.rs) | A crash after every single disk operation of short scenarios |
| [`model.rs`](crates/store/tests/model.rs) | Random histories with crashes and faults, compared with a model |
| [`engine.rs`](crates/store/tests/engine.rs), [`recovery.rs`](crates/store/tests/recovery.rs), [`compaction.rs`](crates/store/tests/compaction.rs), [`damage.rs`](crates/store/tests/damage.rs), [`fsck.rs`](crates/store/tests/fsck.rs), [`listing.rs`](crates/store/tests/listing.rs) | Single properties of the engine |
| [`tests/golden/`](crates/store/tests/golden) | The file formats have not changed |
| [`protocol.rs`](crates/s3api/tests/protocol.rs), [`protocol/large.rs`](crates/s3api/tests/protocol/large.rs) | S3 as PBS and Home Assistant use it, with a signature implementation independent of the server's |
| [`crates/server/tests/server`](crates/server/tests/server) | The finished program from outside, including `kill -9`, memory limits, secrets in logs and the web page |
| [`unraid/test`](unraid/test) | The container image, started with the options of the Unraid template |

These commands run in a container, see [AGENTS.md](AGENTS.md). `./unraid/test` is started directly and uses Docker itself.

```sh
cargo test --workspace                              # everything except the image
MODEL_CASES=200000 cargo test -p store --test model # the long version of the random tests
./unraid/test                                       # builds and tests the image
```

`pbs-load` in `testkit` measures a running server with requests like those of PBS.

## 13. Build and delivery

- **Image:** the [`Dockerfile`](Dockerfile) builds a static program with musl. The final image contains nothing else.
- **CI** ([`ci.yml`](.github/workflows/ci.yml)): runs all tests and the image test. On `main`, it publishes exactly the tested image to `ghcr.io/otonm/packs3`, tagged `latest` and `sha-<commit>`. It only runs when something changed that the tests or the image depend on.
- **Nightly** ([`nightly.yml`](.github/workflows/nightly.yml)): runs the random crash tests with 200,000 cases, and checks the dependencies for known vulnerabilities.
- **Unraid:** [`packs3.xml`](unraid/packs3.xml) is the template, [`docker-compose.yml`](unraid/docker-compose.yml) the alternative.

## 14. Known limits

- **One process, one copy.** There is no replication. A second instance cannot use the same store.
- **Memory grows with the number of objects**, at up to 100 bytes per chunk. A million chunks need up to 100 MB.
- **Large objects** are all looked at for every listing page. This is fine up to thousands of them.
- **Retired segment ids are kept forever** in the delete log, 16 bytes each.
- **Compaction needs quiet.** While uploads never pause for a minute, no space is freed except from segments that are completely dead.
- **The format has version 1 and no migration.** A newer version is recognised by the `STORE` file, so every change to any format must raise the version there.
