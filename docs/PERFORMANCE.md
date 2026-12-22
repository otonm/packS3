# Measuring the speed

`pbs-load` sends what PBS sends: a backup, a restore that compares every byte, a listing and garbage collection. It works below a name of its own and removes everything at the end. Upload targets are 85 % of what the share itself can do.

1. Build both programs. They end up in `dist/`.

   ```sh
   ./dev sh -c 'cargo build --release --locked --target x86_64-unknown-linux-musl -p server -p testkit && mkdir -p dist && cp /cache/target/x86_64-unknown-linux-musl/release/pbs-s3d /cache/target/x86_64-unknown-linux-musl/release/pbs-load dist/'
   ```

2. What the share can do, on Unraid with the server idle:

   ```sh
   mkdir /mnt/user/pbs-s3-bench
   /tmp/pbs-s3d probe bench --dir /mnt/user/pbs-s3-bench
   rmdir /mnt/user/pbs-s3-bench
   ```

3. What the server can do, on the machine where PBS runs. This writes for 45 seconds, so up to 5 GB over a gigabit network, and takes about two minutes:

   ```sh
   export ACCESS_KEY=<access key> SECRET_KEY=<secret key>
   ./pbs-load --address <address of Unraid>:9443 --fingerprint <fingerprint>
   ```

4. Memory and processor time afterwards, on Unraid: `docker stats --no-stream pbs-s3d`

The space comes back a minute later, when compaction runs.

## Results

On the development machine, 2 busy cores, server and `pbs-load` together, data in memory instead of on a disk. This shows only what the program itself costs.

| | |
|---|---|
| Upload of 4 MiB chunks | 270 to 550 MB/s |
| Download, with comparison | 270 to 500 MB/s |
| Listing 435,000 chunks | 1.9 s |
| Memory with 435,000 chunks (1.8 TB of backups) | 45 MiB |
| Memory with 8 connections and few chunks | 38 MiB at most |

Results from the real server are still missing.
