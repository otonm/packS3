# pbs-s3d

A small S3 server for [Proxmox Backup Server](https://pbs.proxmox.com/) (PBS), made for Unraid.

It also stores backups of [Home Assistant](https://www.home-assistant.io/).

PBS stores backups as many small chunks. Most S3 servers create a file or more for each of them, which slows an Unraid array down. pbs-s3d appends them to files of up to 1 GiB, and confirms an upload only when it is on the disk. It supports only what these two use.

> [!WARNING]
> This is new software that has not yet run on Unraid with a real PBS. Use it for a second datastore and keep your existing backups.

## Install

1. **Create a share** named `pbs-s3` on the array, without a cache pool. Split level: split any directory. Minimum free space: at least 2 GiB.

2. **Add the template.** Run this in Unraid's terminal:

   ```sh
   wget -O /boot/config/plugins/dockerMan/templates-user/my-pbs-s3d.xml \
       https://raw.githubusercontent.com/otonm/pbs-s3d/main/unraid/pbs-s3d.xml
   ```

   Then choose `pbs-s3d` under Docker > Add Container, check the ports and folders, and press Apply. The first start creates the settings, the keys and an empty store.

   If the download of the image is denied, log in first with `docker login ghcr.io` and a GitHub token with the `read:packages` scope. Without Unraid's templates, use [unraid/docker-compose.yml](unraid/docker-compose.yml) and give both folders to user 99, group 100.

3. **Open the web page** at `http://<address of Unraid>:9080`. It shows the keys, what is stored, and the settings. Each bucket has its own key, which opens nothing else.

   > [!CAUTION]
   > The page has no login. Everybody in your network can read the keys there and delete backups with them. Never make its port reachable from the internet.

4. **Connect PBS** with the values from the web page. The local cache needs 64 to 128 GiB, best on a disk of its own.

   ```sh
   proxmox-backup-manager s3 endpoint create unraid --endpoint <address of Unraid> --port 9443 \
       --path-style true --access-key <access key> --secret-key <secret key> --fingerprint <fingerprint>
   proxmox-backup-manager datastore create unraid /mnt/datastore/unraid-cache \
       --backend type=s3,client=unraid,bucket=pbs
   ```

5. **Connect Home Assistant**, if you want its backups here too. It needs the integration [S3 Compatible](https://github.com/PhantomPhoton/S3-Compatible).

   1. On the web page, add a bucket such as `homeassistant` under "Buckets and region", and save.
   2. Under "Certificate", create a certificate for the address of Unraid. Do this before you connect PBS, or enter the new fingerprint there.
   3. Download the certificate and copy it to Home Assistant as `/config/pbs-s3d.pem`.
   4. Add the integration with the values that the web page shows for the new bucket: endpoint URL, access key and secret key. Region: `us-west-1`. Verify: `/config/pbs-s3d.pem`.

   Uploads that stop halfway are removed after 24 hours.

If Unraid runs in a VM, set its CPU type to `host`, and never use the disk cache mode "Write back (unsafe)".

## Use

- **Settings** are changed on the web page. Saving restarts the server and interrupts running backups. Open the page by IP address or by a local name such as `tower.local`. Other names are refused, so that websites cannot get at the keys.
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
- **"config.toml is missing" or "No such file" for the keys:** data and settings do not belong together, or one of the two folders is not there. Nothing is created in this case, so that no disk is mistaken for a new one.
- **Damaged chunks** are found by a verification in PBS and uploaded again with the next backup that contains them.

This is not a second copy of your backups. If Unraid is a VM on the Proxmox host that you back up, keep the backup of that VM somewhere else.

## Development

`cargo test --workspace` runs the tests, `./unraid/test` builds and tests the image.

## License

[MIT](LICENSE)
