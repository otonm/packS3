# Probing the Unraid share

This answers one question before the server is trusted with backups: does data that `/mnt/user` reports as synced survive when the VM is stopped?

You need the Unraid VM, a **new, empty test share**, and a second Linux machine that keeps running while the VM is stopped. The second machine must not be a VM or container on Unraid.

## 1. Build and copy

On the development machine:

```sh
./dev sh -c 'cargo build --release --locked --target x86_64-unknown-linux-musl -p server &&
  mkdir -p dist && cp /cache/target/x86_64-unknown-linux-musl/release/pbs-s3d dist/'
scp dist/pbs-s3d root@UNRAID:/tmp/
```

`/tmp` on Unraid is in memory, so copy the file again after every restart, or keep a copy on the array and copy it to `/tmp` from there.

## 2. Prepare the share

Create a share named `pbs-probe`: array only (no cache), minimum free space 2 GiB. Stop other writers to the array. Each round leaves a few GiB on the share; have about 100 GiB free.

```sh
/tmp/pbs-s3d probe caps --dir /mnt/user/pbs-probe
```

All three lines should say `works`.

## 3. Crash round

One round is the minimum. More rounds, at different times, can find rarer failures.

On the second machine, start this once and leave it running:

```sh
./pbs-s3d probe collect --listen 0.0.0.0:9555 --log probe.log
```

Then, for each round:

1. On Unraid: `/tmp/pbs-s3d probe write --dir /mnt/user/pbs-probe --collector SECOND_MACHINE:9555`
2. After 20 to 60 seconds, varying the time, on the Proxmox host: `qm stop UNRAID_VMID`
3. Start the VM and the array again.
4. Copy `probe.log` to Unraid as `/tmp/probe.log` and run
   `/tmp/pbs-s3d probe verify --dir /mnt/user/pbs-probe --log /tmp/probe.log`

`verify` checks all rounds so far, so running it after every few rounds is enough.

**`qm stop` is a hard power-off of the VM.** Unraid will want a parity check after each round. Cancel it between rounds and let it finish after the last one.

**Any record reported as missing or damaged fails the gate.** Keep the share and the log, and stop there.

`qm stop` does not simulate a power failure of the Proxmox host: data that the host had cached still reaches the disks.

## 4. Speed

Run each of these with Unraid's *Settings > Disk Settings > Tunable (md_write_method)* on `read/modify/write`, then on `reconstruct write`:

```sh
/tmp/pbs-s3d probe bench --dir /mnt/user/pbs-probe
mkdir -p /mnt/disk1/pbs-probe-bench
/tmp/pbs-s3d probe bench --dir /mnt/disk1/pbs-probe-bench
rmdir /mnt/disk1/pbs-probe-bench
```

Use a different directory name than the share's on `/mnt/disk1`, as shown. Mixing `/mnt/user` and `/mnt/diskN` paths of the same share can destroy files.

## 5. Results

One round on the owner's Unraid passed on 2026-12-22: 899 acknowledged records, 0 missing or damaged, and all three lines of `caps` said `works`. `bench` has not been run yet.

Delete the test share when you are done.
