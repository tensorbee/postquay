"""Opt-in Linux reboot smoke harness.

Run with ``POSTQUAY_LINUX_REBOOT=1 python3 -m unittest tests.linux_reboot.test_linux_reboot``.
Without the environment variable the test is skipped, so the default local
gate never boots a virtual machine.
"""

import gzip
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
TOOLS = ROOT / ".claude" / "scratch" / "linux-reboot" / "tools"

BUSYBOX = Path(os.environ.get("POSTQUAY_BUSYBOX", "/usr/bin/busybox"))
QEMU_BIN = Path(
    os.environ.get(
        "POSTQUAY_QEMU_BIN", TOOLS / "usr" / "bin" / "qemu-system-x86_64"
    )
)
QEMU_LIB = Path(
    os.environ.get(
        "POSTQUAY_QEMU_LIB", TOOLS / "usr" / "lib" / "x86_64-linux-gnu"
    )
)
QEMU_DATA = Path(os.environ.get("POSTQUAY_QEMU_DATA", TOOLS / "usr" / "share" / "qemu"))
QEMU_MODULES = Path(
    os.environ.get(
        "POSTQUAY_QEMU_MODULES", TOOLS / "usr" / "lib" / "x86_64-linux-gnu" / "qemu"
    )
)
QEMU_BIOS = Path(
    os.environ.get(
        "POSTQUAY_QEMU_BIOS", TOOLS / "usr" / "share" / "seabios" / "bios-256k.bin"
    )
)
QEMU_KERNEL = Path(
    os.environ.get(
        "POSTQUAY_QEMU_KERNEL",
        TOOLS / "boot" / "vmlinuz-7.2.15-76070215-generic",
    )
)
BOOT_TIMEOUT = int(os.environ.get("POSTQUAY_LINUX_REBOOT_TIMEOUT", "240"))

APPLETS = [
    "sh",
    "mount",
    "mkdir",
    "sleep",
    "grep",
    "cat",
    "poweroff",
    "sync",
    "chmod",
    "ls",
]


def _run(argv, **kwargs):
    return subprocess.run(
        argv,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        **kwargs,
    )


def _binary() -> Path:
    override = os.environ.get("POSTQUAY_BIN")
    if override:
        path = Path(override)
        if not path.is_file():
            raise AssertionError(f"POSTQUAY_BIN does not exist: {path}")
        return path
    result = _run(["cargo", "build", "--locked", "--bin", "postquay"], cwd=ROOT)
    if result.returncode != 0:
        raise AssertionError(f"cargo build failed:\n{result.stdout}")
    return ROOT / "target" / "debug" / "postquay"


def _dynamic_libraries(binary: Path):
    result = _run(["ldd", str(binary)])
    if result.returncode != 0:
        raise AssertionError(f"ldd failed:\n{result.stdout}")
    libraries = []
    for line in result.stdout.splitlines():
        line = line.strip()
        if "=>" in line:
            path = line.split("=>", 1)[1].strip().split(" ", 1)[0]
        elif line.startswith("/"):
            path = line.split(" ", 1)[0]
        else:
            continue
        if path.startswith("/") and Path(path).is_file():
            libraries.append(Path(path))
    return libraries


def _build_initramfs(root: Path, binary: Path, probe: Path, initramfs: Path):
    for directory in ["bin", "sbin", "proc", "sys", "dev", "tmp", "state", "lib64"]:
        (root / directory).mkdir(parents=True, exist_ok=True)

    shutil.copy2(BUSYBOX, root / "bin" / "busybox")
    for applet in APPLETS:
        (root / "bin" / applet).symlink_to("busybox")
    # Debug sections add hundreds of megabytes to the guest's initramfs.
    # Strip only the temporary guest copy and keep the executable code intact.
    guest_binary = root / "bin" / "postquay"
    shutil.copy2(binary, guest_binary)
    stripped = _run(["strip", "--strip-debug", str(guest_binary)])
    if stripped.returncode != 0:
        raise AssertionError(f"could not strip the guest binary:\n{stripped.stdout}")
    shutil.copy2(probe, root / "bin" / "snapshot")
    shutil.copy2(HERE / "guest" / "init", root / "init")
    (root / "init").chmod(0o755)

    for library in _dynamic_libraries(binary):
        destination = root / library.relative_to("/")
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(library, destination)

    find = subprocess.Popen(
        ["find", ".", "-print0"], cwd=root, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
    )
    cpio = subprocess.Popen(
        ["cpio", "--null", "-o", "--format=newc"],
        cwd=root,
        stdin=find.stdout,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )
    find.stdout.close()
    with initramfs.open("wb") as archive:
        gzip_process = subprocess.Popen(
            ["gzip", "-9"], stdin=cpio.stdout, stdout=archive, stderr=subprocess.DEVNULL
        )
        cpio.stdout.close()
        gzip_process.communicate()
        cpio.wait()
        find.wait()
    if gzip_process.returncode != 0 or cpio.returncode != 0 or find.returncode != 0:
        raise AssertionError("failed to build the initramfs")


def _build_disk(disk: Path):
    result = _run(["mke2fs", "-q", "-F", "-t", "ext4", str(disk), "64M"])
    if result.returncode != 0:
        raise AssertionError(f"mke2fs failed:\n{result.stdout}")


def _boot(disk: Path, initramfs: Path) -> str:
    environment = dict(os.environ)
    environment["LD_LIBRARY_PATH"] = str(QEMU_LIB)
    environment["QEMU_MODULE_DIR"] = str(QEMU_MODULES)
    command = [
        str(QEMU_BIN),
        "-machine",
        "q35,accel=tcg",
        "-cpu",
        "max",
        "-m",
        "512M",
        "-smp",
        "1",
        "-kernel",
        str(QEMU_KERNEL),
        "-initrd",
        str(initramfs),
        "-append",
        "console=ttyS0 rdinit=/init panic=1 loglevel=4",
        "-drive",
        f"file={disk},if=virtio,format=raw,cache=writeback",
        "-display",
        "none",
        "-vga",
        "none",
        "-serial",
        "stdio",
        "-monitor",
        "none",
        "-no-reboot",
        "-nic",
        "none",
        "-bios",
        str(QEMU_BIOS),
        "-L",
        str(QEMU_DATA),
    ]
    try:
        result = subprocess.run(
            command,
            env=environment,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=BOOT_TIMEOUT,
        )
    except subprocess.TimeoutExpired as error:
        output = error.stdout or ""
        if isinstance(output, bytes):
            output = output.decode("utf-8", "replace")
        raise AssertionError(
            f"QEMU boot timed out after {BOOT_TIMEOUT}s:\n{output}"
        ) from error
    if result.returncode != 0:
        raise AssertionError(
            f"QEMU exited with {result.returncode}:\n{result.stdout}"
        )
    return result.stdout


def _line(output: str, prefix: str) -> str:
    matches = [line for line in output.splitlines() if line.startswith(prefix)]
    if not matches:
        raise AssertionError(f"missing serial evidence {prefix!r}:\n{output}")
    return matches[-1][len(prefix) :]


def _json_line(output: str, prefix: str):
    return json.loads(_line(output, prefix))


def _channels(snapshot):
    return {
        channel["name"]: channel
        for channel in snapshot["data"]["channels"]
    }


class LinuxRebootSmoke(unittest.TestCase):
    @unittest.skipUnless(
        os.environ.get("POSTQUAY_LINUX_REBOOT") == "1",
        "set POSTQUAY_LINUX_REBOOT=1 to run the disposable QEMU reboot smoke",
    )
    def test_manual_stop_survives_a_guest_reboot(self):
        for path in [QEMU_BIN, QEMU_BIOS, QEMU_KERNEL, BUSYBOX]:
            self.assertTrue(path.is_file(), f"missing prerequisite: {path}")
        for tool in ["gcc", "strip", "cpio", "gzip", "mke2fs"]:
            self.assertIsNotNone(shutil.which(tool), f"missing prerequisite: {tool}")

        binary = _binary()
        with tempfile.TemporaryDirectory(prefix="pq-linux-reboot-") as temporary:
            workspace = Path(temporary)
            root = workspace / "initramfs"
            root.mkdir()
            probe = workspace / "snapshot"
            compiled = _run(
                [
                    "gcc",
                    "-static",
                    "-O2",
                    "-o",
                    str(probe),
                    str(HERE / "guest" / "snapshot.c"),
                ]
            )
            self.assertEqual(compiled.returncode, 0, compiled.stdout)

            initramfs = workspace / "initramfs.cpio.gz"
            _build_initramfs(root, binary, probe, initramfs)
            disk = workspace / "state.ext4"
            _build_disk(disk)

            first = _boot(disk, initramfs)
            second = _boot(disk, initramfs)

        for output in (first, second):
            self.assertNotIn("PQ-FAIL", output)
            self.assertNotIn("PQ-GUARD", output)

        self.assertIn("PQ-DONE-BOOT1", first)
        self.assertIn("PQ-DONE-BOOT2", second)

        first_boot_id = _line(first, "PQ-BOOT-ID ")
        second_boot_id = _line(second, "PQ-BOOT-ID ")
        self.assertNotEqual(first_boot_id, second_boot_id, "boot ID did not change")

        before_stop = _json_line(first, "PQ-BOOT1-SNAPSHOT ")
        self.assertTrue(before_stop["ok"], before_stop)
        channels = _channels(before_stop)
        self.assertEqual(channels["alpha"]["desired"], "stopped")
        self.assertEqual(channels["beta"]["desired"], "running")
        self.assertFalse(before_stop["data"]["manual_stop"])

        stopped = _json_line(first, "PQ-BOOT1-STOP ")
        self.assertEqual(stopped["data"]["state"], "stopped")
        self.assertTrue(stopped["data"]["manual_stop"])

        state = _json_line(first, "PQ-BOOT1-STATE ")
        self.assertEqual(state["data"]["state"], "stopped")
        self.assertTrue(state["data"]["manual_stop"])

        skipped = _json_line(second, "PQ-BOOT2-RUN ")
        self.assertEqual(_line(second, "PQ-BOOT2-RUN-RC ").strip(), "0")
        self.assertEqual(skipped["data"]["state"], "skipped")
        self.assertEqual(skipped["data"]["reason"], "manual_stop")
        self.assertTrue(skipped["data"]["manual_stop"])

        status = _json_line(second, "PQ-BOOT2-STATUS ")
        self.assertEqual(_line(second, "PQ-BOOT2-STATUS-RC ").strip(), "0")
        self.assertTrue(status["ok"], status)
        self.assertEqual(status["data"]["state"], "stopped")
        self.assertTrue(status["data"]["manual_stop"])

        pre_start = _json_line(second, "PQ-BOOT2-PRE-START ")
        self.assertEqual(pre_start["data"]["state"], "stopped")
        self.assertTrue(pre_start["data"]["manual_stop"])

        after_start = _json_line(second, "PQ-BOOT2-SNAPSHOT ")
        self.assertTrue(after_start["ok"], after_start)
        channels = _channels(after_start)
        self.assertEqual(channels["alpha"]["desired"], "stopped")
        self.assertEqual(channels["beta"]["desired"], "running")
        self.assertFalse(after_start["data"]["manual_stop"])
