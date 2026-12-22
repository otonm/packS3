# pbs-s3d

A small S3 server for [Proxmox Backup Server](https://pbs.proxmox.com/) (PBS), made for Unraid.

PBS stores backups as many small chunks. Most S3 servers create a file or more for each of them, which slows an Unraid array down. pbs-s3d appends them to files of up to 1 GiB, and confirms an upload only when it is on the disk. It supports only what PBS uses.

> [!WARNING]
> This is new software that has not yet run on Unraid with a real PBS. Use it for a second datastore and keep your existing backups.

## Install

1. **Create a share** named `pbs-s3` on the array, without a cache pool. Split level: split any directory. Minimum free space: at least 2 GiB.

2. **Create the configuration.** Copy [unraid/config.toml](unraid/config.toml) to `/mnt/user/appdata/pbs-s3d/config.toml`, then run this in Unraid's terminal:

   ```sh
   chown -R 99:100 /mnt/user/pbs-s3 /mnt/user/appdata/pbs-s3d
   docker run --rm -v /mnt/user/pbs-s3:/data -v /mnt/user/appdata/pbs-s3d:/config \
       ghcr.io/otonm/pbs-s3d init --config /config/config.toml
   ```

   It prints the access key, secret key and fingerprint for PBS. If the download is denied, log in first with `docker login ghcr.io` and a GitHub token with the `read:packages` scope.

3. **Start the server** with [unraid/docker-compose.yml](unraid/docker-compose.yml). Or copy [unraid/pbs-s3d.xml](unraid/pbs-s3d.xml) to `/boot/config/plugins/dockerMan/templates-user/my-pbs-s3d.xml` and choose it under Docker > Add Container.

4. **Connect PBS**, in its shell. The local cache needs 64 to 128 GiB, best on a disk of its own.

   ```sh
   proxmox-backup-manager s3 endpoint create unraid --endpoint <address of Unraid> --port 9443 \
       --path-style true --access-key <access key> --secret-key <secret key> --fingerprint <fingerprint>
   proxmox-backup-manager datastore create unraid /mnt/datastore/unraid-cache \
       --backend type=s3,client=unraid,bucket=pbs
   ```

If Unraid runs in a VM, set its CPU type to `host`, and never use the disk cache mode "Write back (unsafe)".

## Use

- **Update:** pull the new image and recreate the container. Older versions have tags such as `sha-1a2b3c4`.
- **Free space** comes back after garbage collection in PBS and a minute without uploads. This needs 2 GiB of free space.
- **Check all data:** stop the server, then run the following. It changes nothing.

  ```sh
  docker run --rm -v /mnt/user/pbs-s3:/data:ro -v /mnt/user/appdata/pbs-s3d:/config:ro \
      ghcr.io/otonm/pbs-s3d fsck --config /config/config.toml
  ```

## Problems

- **Crash or power failure:** start the server again, and let Unraid's parity check finish.
- **"segments are missing" or "the delete log is missing":** a disk is probably missing. Bring it back. If it is lost for good, start once with `serve --config /config/config.toml --accept-missing-segments`, then verify the datastore in PBS. **This is final:** the missing files are deleted if the disk ever returns.
- **"the store is now read-only":** writing failed, for example because the array is full. Restores still work. Fix the cause and restart.
- **Damaged chunks** are found by a verification in PBS and uploaded again with the next backup that contains them.

This is not a second copy of your backups. If Unraid is a VM on the Proxmox host that you back up, keep the backup of that VM somewhere else.

## Development

`cargo test --workspace` runs the tests, `./unraid/test` builds and tests the image.

## License

[MIT](LICENSE)
