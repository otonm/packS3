<img src="crates/server/src/icon.svg" alt="" width="96">

# packS3

A small S3 server for backups, made for Unraid. It stores the backups of [Proxmox Backup Server](https://pbs.proxmox.com/) (PBS) and [Home Assistant](https://www.home-assistant.io/), and supports only what these two use.

PBS stores backups as many small chunks. Most S3 servers create a file or more for each of them, which slows an Unraid array down. packS3 appends everything to files of up to 1 GiB, and confirms an upload only when it is on the disk.

## Install

1. **Create a share** named `packs3` on the array, without a cache pool. Split level: split any directory. Minimum free space: at least 2 GiB.

2. **Add the template.** Run this in Unraid's terminal:

   ```sh
   wget -O /boot/config/plugins/dockerMan/templates-user/my-packs3.xml \
       https://raw.githubusercontent.com/otonm/packS3/main/unraid/packs3.xml
   ```

   Then choose `packs3` under Docker > Add Container, check the ports and folders, and press Apply. If your share has another name, change "Data". The first start creates the settings, a certificate and an empty store.

   Without Unraid's templates, use [unraid/docker-compose.yml](unraid/docker-compose.yml).

3. **Open the web page** at `http://<address of Unraid>:9080`. It shows the keys, what is stored, and the settings. Do this first, because it restarts the server, and a new certificate changes the fingerprint:

   - Under "Buckets and region", add a bucket for each client, such as `pbs` and `homeassistant`, and save. There are none at the start. Each bucket has its own key, which opens nothing else.
   - For Home Assistant: under "Certificate", create a certificate for the address of Unraid. Home Assistant checks the address, PBS only the fingerprint.

   > [!CAUTION]
   > The page has no login. Everybody in your network can read the keys there and delete backups and buckets. Never make its port reachable from the internet.

4. **Connect PBS** with the values that the web page shows for its bucket, here `pbs`. The local cache needs 64 to 128 GiB, best on a disk of its own.

   ```sh
   proxmox-backup-manager s3 endpoint create unraid --endpoint <address of Unraid> --port 9443 \
       --path-style true --access-key <access key> --secret-key <secret key> --fingerprint <fingerprint>
   proxmox-backup-manager datastore create unraid /mnt/datastore/unraid-cache \
       --backend type=s3,client=unraid,bucket=pbs
   ```

5. **Connect Home Assistant** with the integration [S3 Compatible](https://github.com/PhantomPhoton/S3-Compatible).

   1. Download the certificate from the web page and copy it to Home Assistant as `/config/packs3.pem`.
   2. Add the integration with the values that the web page shows for its bucket: endpoint URL, access key and secret key. Region: `us-west-1`. Verify: `/config/packs3.pem`.

If Unraid runs in a VM, set its CPU type to `host`, and never use the disk cache mode "Write back (unsafe)".

## Use

- **Settings** are changed on the web page. Saving restarts the server and interrupts running backups. Open the page by IP address, by a local name such as `tower.local`, or by its Tailscale name (`.ts.net`). Other names are refused, so that websites cannot get at the keys.
- **Update:** pull the new image and recreate the container, in Unraid with "Force Update". Older versions have tags such as `sha-1a2b3c4`.

  Unraid keeps the settings of an existing container when the template changes. If yours was created before December 24, 2026, edit it once: in the Advanced View, copy the Extra Parameters (`ExtraParams`) from the [template](unraid/packs3.xml), and add a variable with the key `PACKS3_LOG_LEVEL` and the value `info`. Images from before `sha-1d844e9` need `--user=99:100` there instead of `--user=0:0`, or they run as root.
- **Remove a bucket** on the web page to delete it with all its backups and its key. This cannot be undone. Remove its datastore in PBS, or the integration in Home Assistant, too. The space comes back as described below.
- **New key:** if a key may have leaked, press "Replace" next to it on the web page, then enter the new one in PBS or Home Assistant. The old one stops working at once.
- **New certificate:** enter the new fingerprint in PBS and copy the new file to Home Assistant. Until then neither can connect.
- **Free space** comes back after garbage collection in PBS, or after Home Assistant deletes a backup, and a minute without uploads. This needs 2 GiB of free space, so uploads are refused when less than 3 GiB are left. Uploads that stop halfway are removed after 24 hours.
- **Check all data:** stop the server, then run the following, with the paths of your folders. It changes nothing.

  ```sh
  docker run --rm -v /mnt/user/packs3:/data:ro -v /mnt/user/appdata/packs3:/config:ro \
      ghcr.io/otonm/packs3 fsck --config /config/config.toml
  ```

## Problems

- **Crash or power failure:** start the server again, and let Unraid's parity check finish.
- **"segments are missing" or "the delete log is missing":** a disk is probably missing. Bring it back. If it is lost for good, start once with `serve --config /config/config.toml --accept-missing-segments`, then verify the datastore in PBS, and make a new backup in Home Assistant. **This is final:** the missing files are deleted if the disk ever returns.
- **"not enough free space, refusing uploads":** less than 3 GiB are left on the share. Restores and deleting still work. Delete old backups and run garbage collection in PBS, or add space. Uploads then work again without a restart.
- **"the store was written by a newer version":** use the newer image again. The data is fine.
- **"the store is now read-only":** writing failed, for example because the array is full. Restores still work. Fix the cause and restart.
- **"must be empty at the first start":** the share already contains files, which the message lists. Move them away, also hidden ones, or choose an empty share.
- **"of an earlier installation":** only the data or only the settings and keys were found. The message says what is missing. Nothing is created in this case, so that a missing disk is not mistaken for a new installation.
- **"access denied":** the folders must belong to the user that the message names, `99:100` on Unraid. Check first that "Data" is the path of your share. Docker creates missing folders for root. The server gives them to the right user when it starts, but only if they are empty, and if the container has the Extra Parameters of the template, see "Update". Correct all others with `chown -R 99:100 <folder>`.
- **Something else:** set "Log level" to `debug` in the container's settings, or `PACKS3_LOG_LEVEL=debug` with Docker Compose. If the setting is not there, see "Update". The log then shows every request and connection error, but never secret keys. Set it back to `info` afterwards.
- **Damaged chunks** are found by a verification in PBS and uploaded again with the next backup that contains them. A damaged backup of Home Assistant cannot be repaired: its download stops early. Delete it and make a new one.
- **The container is killed for using too much memory:** the server keeps up to 100 bytes in memory for each chunk. From about 5 million chunks, very roughly 10 TB, raise `--memory` under Extra Parameters, or `mem_limit` with Docker Compose.

This is not a second copy of your backups. If Unraid is a VM on the Proxmox host that you back up, keep the backup of that VM somewhere else.

## Development

Building and testing needs only Docker. [AGENTS.md](AGENTS.md) has the command for the tests, `./unraid/test` builds and tests the image, and [ARCHITECTURE.md](ARCHITECTURE.md) describes how it works.

## License

[MIT](LICENSE)
