# Linux reboot smoke

Opt-in, disposable QEMU smoke test for the local service reboot contract. It
boots an x86_64 TCG guest with no network, a synthetic busybox initramfs and a
single temporary ext4 virtio disk. Nothing on the host is mounted, rebooted or
reconfigured.

The guest runs the same `postquay service run` entry point that a login
supervisor invokes, not a full desktop login. It proves:

- the kernel boot ID changes between the two boots;
- a manual `postquay service stop` persists in the synthetic state directory;
- `postquay service run` after reboot exits successfully without starting the
  daemon while the manual stop is durable;
- an explicit `postquay service start` clears the manual stop and restores the
  persisted channel states: `alpha` stopped, `beta` running.

## Prerequisites

- Linux x86_64 host with `gcc`, `strip`, `cpio`, `gzip`, `mke2fs`, `timeout` and a static
  `/usr/bin/busybox`.
- The extracted QEMU assets under
  `.claude/scratch/linux-reboot/tools` (or point the environment variables below
  at an equivalent tree). The kernel must have `CONFIG_VIRTIO_BLK=y`,
  `CONFIG_EXT4_FS=y` and `CONFIG_DEVTMPFS=y`.
- A built `postquay` binary, or `POSTQUAY_BIN` pointing at one. The harness
  builds `target/debug/postquay` with `cargo build --locked` otherwise. The guest
  receives a temporary copy with debug sections removed.

## Run

```sh
POSTQUAY_LINUX_REBOOT=1 python3 -m unittest tests.linux_reboot.test_linux_reboot
```

The test skips by default, so `scripts/verify.py` and CI do not boot a guest.
Run it under a timeout as well as the harness's own per-boot timeout:

```sh
timeout 900 env POSTQUAY_LINUX_REBOOT=1 \
  python3 -m unittest tests.linux_reboot.test_linux_reboot
```

## Configuration

| Variable | Default |
| --- | --- |
| `POSTQUAY_LINUX_REBOOT` | unset (skip); set to `1` to run |
| `POSTQUAY_BIN` | built `target/debug/postquay` |
| `POSTQUAY_BUSYBOX` | `/usr/bin/busybox` |
| `POSTQUAY_QEMU_BIN` | `.claude/scratch/linux-reboot/tools/usr/bin/qemu-system-x86_64` |
| `POSTQUAY_QEMU_LIB` | `.claude/scratch/linux-reboot/tools/usr/lib/x86_64-linux-gnu` |
| `POSTQUAY_QEMU_DATA` | `.claude/scratch/linux-reboot/tools/usr/share/qemu` |
| `POSTQUAY_QEMU_MODULES` | `.claude/scratch/linux-reboot/tools/usr/lib/x86_64-linux-gnu/qemu` |
| `POSTQUAY_QEMU_BIOS` | `.claude/scratch/linux-reboot/tools/usr/share/seabios/bios-256k.bin` |
| `POSTQUAY_QEMU_KERNEL` | `.claude/scratch/linux-reboot/tools/boot/vmlinuz-7.2.15-76070215-generic` |
| `POSTQUAY_LINUX_REBOOT_TIMEOUT` | `240` seconds per boot |

Temporary initramfs and disk files live in the system temporary directory, never
under `.claude`. The init script refuses to run unless it is PID 1 inside the
guest and the virtio block device is present.

## Evidence

Serial lines prefixed with `PQ-` carry the evidence out of the guest:

- `PQ-BOOT-ID` from `/proc/sys/kernel/random/boot_id`;
- `PQ-BOOT1-SNAPSHOT`, `PQ-BOOT1-STOP`, `PQ-BOOT1-STATE`;
- `PQ-BOOT2-RUN-RC`, `PQ-BOOT2-RUN`, `PQ-BOOT2-STATUS-RC`, `PQ-BOOT2-STATUS`,
  `PQ-BOOT2-PRE-START`, `PQ-BOOT2-SNAPSHOT`;
- `PQ-DONE-BOOT1` and `PQ-DONE-BOOT2` as explicit completion markers.

Any `PQ-FAIL` or `PQ-GUARD` line fails the test, as do a missing boot ID change,
a daemon that starts while the manual stop is durable, or channel states that do
not survive the explicit restart.
