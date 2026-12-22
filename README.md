# pbs-s3d

A small S3 server for [Proxmox Backup Server](https://pbs.proxmox.com/) (PBS), made for Unraid.

PBS stores a backup as thousands of chunks of up to 4 MiB. Most S3 servers create one or more files for each, which slows an Unraid array down. pbs-s3d appends the chunks to files of up to 1 GiB. A reply is only sent once the data is on the disk.

It supports what PBS uses and nothing else. It is not a general S3 server.

> [!WARNING]
> This is new software. It has passed its tests, but has not yet run on Unraid with a real PBS. Use it for a second datastore, and keep your existing backups until it has proved itself. It is not a second copy: important backups need another target too.

## Install on Unraid

1. **Create a share** named `pbs-s3`. Primary storage: array, no secondary storage (so no cache pool and no mover). Split level: split any directory. Minimum free space: at least 2 GiB.

2. **Get the image** in Unraid's terminal. GitHub builds and tests it on every change to `main`. As long as the image is private, you need to log in first, with a [classic personal access token](https://github.com/settings/tokens) that has only the `read:packages` scope as the password:

   ```sh
   docker login ghcr.io -u <GitHub user name>
   docker pull ghcr.io/otonm/pbs-s3d:latest
   ```

   Unraid forgets the login when it restarts. The image stays, so you only need to log in again to update.

3. **Create the configuration** in Unraid's terminal. Copy [unraid/config.toml](unraid/config.toml) to `/mnt/user/appdata/pbs-s3d/config.toml`, then:

   ```sh
   chown -R 99:100 /mnt/user/pbs-s3 /mnt/user/appdata/pbs-s3d
   docker run --rm -v /mnt/user/pbs-s3:/data -v /mnt/user/appdata/pbs-s3d:/config \
       ghcr.io/otonm/pbs-s3d init --config /config/config.toml
   ```

   This prints an access key, a secret key and a fingerprint. PBS needs all three. The keys are also in `credentials.toml`.

4. **Start it**, either with [unraid/docker-compose.yml](unraid/docker-compose.yml), or by copying [unraid/pbs-s3d.xml](unraid/pbs-s3d.xml) to `/boot/config/plugins/dockerMan/templates-user/my-pbs-s3d.xml` and choosing it under Docker > Add Container.

5. **Connect PBS**, in its shell:

   ```sh
   proxmox-backup-manager s3 endpoint create unraid --endpoint <address of Unraid> --port 9443 \
       --path-style true --access-key <access key> --secret-key <secret key> --fingerprint <fingerprint>
   proxmox-backup-manager datastore create unraid /mnt/datastore/unraid-cache \
       --backend type=s3,client=unraid,bucket=pbs
   ```

   PBS needs a local cache directory. Proxmox recommends 64 to 128 GiB on a disk of its own.

If Unraid runs in a VM, set its CPU type to `host`, so that checksums are calculated in hardware. Do not use the cache mode "Write back (unsafe)" for its disks: acknowledged backups could be lost.

## Everyday use

**Space** of deleted chunks comes back in two steps. First, garbage collection in PBS deletes them. Then pbs-s3d rewrites files that are mostly empty, after a minute without uploads. It needs 2 GiB of free space for that.

**Health and metrics** are only available inside the container, on port 9000. Docker shows the health. For the metrics:

```sh
nsenter -n -t $(docker inspect -f '{{.State.Pid}}' pbs-s3d) curl -s http://127.0.0.1:9000/metrics
```

**Check everything** that is stored, with the server stopped. This reads all data and changes nothing:

```sh
docker stop pbs-s3d
docker run --rm -v /mnt/user/pbs-s3:/data:ro -v /mnt/user/appdata/pbs-s3d:/config:ro \
    ghcr.io/otonm/pbs-s3d fsck --config /config/config.toml
docker start pbs-s3d
```

**Update:** pull the new image, then recreate the container. Data and keys stay. Every version also has a tag such as `sha-1a2b3c4`, in case you want to go back.

## When something goes wrong

**After a crash or power failure**, just start it again. It finds the last complete write by itself. Let Unraid's parity check finish and look at the result: pbs-s3d cannot repair parity.

**"segments are missing"** or **"the delete log is missing"** at startup means that files are gone, usually because a disk is missing. The server refuses to start, so that nothing makes it worse. Bring the disk back.

If the disk is lost for good, start once with `serve --config /config/config.toml --accept-missing-segments`. **This is final.** The missing files are given up, and removed if the disk ever comes back. Then run a verification in PBS. It finds the backups that are incomplete.

**A damaged chunk** is delivered as it is, with an error in the log. PBS notices during verification, sets it aside, and uploads it again with the next backup that contains it.

**"the store is now read-only"** means that writing failed several times, for example because the array is full. Restores still work. Fix the cause, then restart.

**Losing a disk** of the array without parity means losing the files on it. The file `STORE` and the directory `deletes` are small but essential.

**If Unraid is a VM on the Proxmox host** that you back up, keep the backup of that VM somewhere else. You would need it to reach the others.

## Safety

These are tested automatically: stopping the disk after every single write, random histories with failing disks, 100 rounds of `kill -9` during uploads. All operations of Proxmox's own S3 client (version 1.4.3) also work. That test is started by hand.

On the owner's Unraid server, a VM was cut off once with `qm stop` while writing, and no acknowledged data was lost. That is one try only. It also does not simulate a power failure of the host, because the host keeps running and still writes what it has in memory.

## Development

Everything runs in Docker, nothing is installed.

| Command | Purpose |
|---|---|
| `./dev check` | All checks and tests |
| `./unraid/test` | Builds and tests the image |
| `./proxmox-client/test` | Tests with Proxmox's own S3 client (needs about 2 GB) |

[Original specification](PLAN.md) · [Design](docs/superpowers/specs/2026-12-22-pbs-s3d-design.md) · [Implementation plan and status](docs/superpowers/plans/2026-12-22-pbs-s3d.md) · [Decisions](docs/DECISIONS.md) · [Testing a share](docs/PROBE.md) · [Measuring the speed](docs/PERFORMANCE.md)
