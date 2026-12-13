#!/usr/bin/env python3
"""Exercise release-archive installation without root, downloads or hardware.

Requires gio (libglib2.0-bin) and desktop-file-validate (desktop-file-utils).
The installed fixture only records its argv; it never opens an image or a UI.
"""

import fcntl
import hashlib
import os
from pathlib import Path
import pty
import pwd
import select
import shlex
import shutil
import signal
import subprocess
import tempfile
import threading
import time
import unittest
import zipfile


LINUX = Path(__file__).resolve().parents[1]
# The installer is a POSIX script; another shell can be named to run the same tests under it
# (for example "dash" or "busybox sh").
SHELL = os.environ.get("A2O_INSTALL_TEST_SHELL", "sh").split()
SERVICE = Path("Program Files/LeiaSR/Platform/bin/SRService.exe")


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="any2odyssey-install-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.archive = self.root / "archive"
        self.archive.mkdir()
        shutil.copyfile(LINUX / "install.sh", self.archive / "install.sh")
        shutil.copyfile(LINUX / "any2odyssey.desktop", self.archive / "any2odyssey.desktop")
        (self.archive / "any2odyssey").write_text(
            '#!/bin/sh\nprintf "%s\\000" "$0" "$@" > "$A2O_INSTALL_TEST_LOG"\n'
        )
        (self.archive / "any2odyssey.png").write_bytes(b"test icon")
        (self.archive / "wine-lens").mkdir()
        setup = self.archive / "wine-lens" / "setup.sh"
        setup.write_text('#!/bin/sh\nprintf "%s\\000" "$@" > "$A2O_INSTALL_TEST_SETUP_LOG"\n')
        setup.chmod(0o755)
        self.log = self.root / "launched-argv"
        self.setup_log = self.root / "setup-argv"
        # A stand-in for /: the installer looks under it for the lens board, mounted drives, the
        # mount table and /sys. While it is set the installer runs nothing with sudo.
        self.system = self.root / "system"
        for folder in ["dev", "proc/self", "sys/class/block", "mnt", "media"]:
            (self.system / folder).mkdir(parents=True)
        self.mounts = ["rootfs / rootfs rw 0 0"]
        self.write_mounts()
        self.env = dict(os.environ, ANY2ODYSSEY_DATA_DIR=str(self.root / "data"),
                        A2O_INSTALL_TEST_LOG=str(self.log),
                        A2O_INSTALL_TEST_SETUP_LOG=str(self.setup_log),
                        A2O_INSTALL_TEST_ROOT=str(self.system))

    @unittest.skipUnless(os.uname().machine == "x86_64" and shutil.which("cc"), "x86_64 runtime and cc required")
    def test_depth_runtime_finds_libraries_in_the_loader_path(self):
        data = self.root / "data"
        data.mkdir(exist_ok=True)
        lib = self.root / "libraries"
        lib.mkdir()
        shared = lib / "stub.so"
        subprocess.run(["cc", "-x", "c", "-shared", "-fPIC", "-", "-o", str(shared)],
                       input="void fixture(void) {}\n", text=True, check=True)
        for name in ["libcudart.so.13", "libcublas.so.13", "libcurand.so.10", "libcudnn.so.9"]:
            (lib / name).symlink_to(shared)
        tools = self.root / "runtime-tools"
        tools.mkdir()
        (tools / "ldconfig").write_text("#!/bin/sh\nexit 1\n")
        # An interrupted download occupies the space needed by the next run.
        # Report room only after setup has reclaimed it, independent of /tmp size.
        stale = data / ".depth-runtime.abandoned"
        stale.mkdir()
        (stale / "pid").write_text("2147483647")
        (tools / "df").write_text(
            f'#!/bin/sh\nfree=9000000\n[ ! -d {shlex.quote(str(stale))} ] || free=4000000\n'
            'printf "Filesystem blocks used free\nfixture 10000000 0 %s\n" "$free"\n')
        python = shlex.quote(shutil.which("python3"))
        (tools / "python3").write_text(
            '#!/bin/sh\nif [ "$1" = -m ] && [ "$2" = venv ]; then echo reached-venv >&2; exit 1; fi\n'
            f'exec {python} "$@"\n')
        for tool in tools.iterdir():
            tool.chmod(0o755)
        env = dict(self.env, PATH=f"{tools}:{self.env['PATH']}", LD_LIBRARY_PATH=str(lib))
        script = LINUX.parents[1] / "contrib/depth-runtime/setup.sh"
        result = subprocess.run([*SHELL, str(script)], env=env, text=True, capture_output=True, timeout=30)
        self.assertIn("reached-venv", result.stderr, result.stderr)

    def install(self, prefix, *extra):
        return self.run_installer("--prefix", str(prefix), "--no-deps", "--no-udev", "--no-model",
                                  "--no-odyssey", *extra)

    def run_installer(self, *arguments):
        return subprocess.run(
            [*SHELL, str(self.archive / "install.sh"), *arguments],
            cwd=self.root, env=self.env, text=True, capture_output=True, timeout=30,
            stdin=subprocess.DEVNULL,
        )

    def without_locks(self, tools):
        """Put a flock into `tools` that answers as in a folder without locks (some network file systems).

        The installer then runs beside another one instead of waiting for it, which is what the tests that
        start a second run in the middle of the first arrange: each step must still hold by itself.
        """
        (tools / "flock").write_text("#!/bin/sh\nexit 2\n")
        (tools / "flock").chmod(0o755)

    def write_mounts(self):
        (self.system / "proc/self/mounts").write_text("".join(line + "\n" for line in self.mounts))

    def block_device(self, name, bus, removable="0", under=(), card=None):
        """A disk with one partition in the stand-in /sys; returns the partition's kernel name.

        `card` is what an MMC host says its card is: "SD" for a memory card, "MMC" for soldered eMMC.
        """
        disk = self.system / "sys/devices" / bus / "block" / name
        partition = disk / (name + "1")
        partition.mkdir(parents=True)
        (partition / "partition").write_text("1\n")
        (disk / "removable").write_text(removable + "\n")
        if card:
            (disk / "device").mkdir()
            (disk / "device" / "type").write_text(card + "\n")
        (disk / "slaves").mkdir()
        for lower in under:
            (disk / "slaves" / lower).symlink_to(self.system / "sys/class/block" / lower)
        (self.system / "sys/class/block" / name).symlink_to(disk)
        (self.system / "sys/class/block" / partition.name).symlink_to(partition)
        return partition.name

    def windows_drive(self, where, device=None, system_folder="Windows/System32", fstype="ntfs3"):
        """A mounted drive with Leia's runtime; `device` is the partition the mount table names."""
        drive = self.system / where
        (drive / SERVICE).parent.mkdir(parents=True)
        (drive / SERVICE).write_bytes(b"MZ")
        if system_folder:
            (drive / system_folder).mkdir(parents=True)
        if device:
            point = str(drive).replace("\\", "\\134").replace(" ", "\\040")
            self.mounts.append(f"/dev/{device} {point} {fstype} ro 0 0")
            self.write_mounts()
        return drive

    def prepare_odyssey(self, *extra):
        """Install with the Odyssey 3D step, as if the monitor were connected."""
        (self.system / "dev/odyssey-lens").touch()
        return self.run_installer("--prefix", str(self.root / "prefix"), "--no-deps", "--no-udev",
                                  "--no-model", *extra)

    def setup_ran_with(self):
        if not self.setup_log.exists():
            return None
        return [os.fsdecode(part) for part in self.setup_log.read_bytes().split(b"\0")[:-1]]

    def check_launcher(self, prefix):
        prefix = Path(prefix)
        installed = prefix if prefix.is_absolute() else self.root / prefix
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        binary = installed / "bin" / "any2odyssey"
        desktop = installed / "share" / "applications" / "any2odyssey.desktop"
        self.assertTrue(binary.is_file())
        valid = subprocess.run(["desktop-file-validate", str(desktop)],
                               text=True, capture_output=True, timeout=10)
        self.assertEqual(valid.returncode, 0, valid.stdout + valid.stderr)
        picture = self.root / "picture with spaces & %f.png"
        picture.write_bytes(b"test image")
        self.log.unlink(missing_ok=True)
        # Launch from outside the installer's working directory, as a menu does.
        launched = subprocess.run(["gio", "launch", str(desktop), str(picture)],
                                  cwd=self.archive, env=self.env, text=True,
                                  capture_output=True, timeout=10)
        self.assertEqual(launched.returncode, 0, launched.stdout + launched.stderr)
        expected = [os.fsencode(binary), os.fsencode(picture)]
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if self.log.exists() and self.log.read_bytes().split(b"\0")[:-1] == expected:
                break
            time.sleep(0.01)
        self.assertTrue(self.log.exists(), "desktop launcher did not run the installed program")
        self.assertEqual(self.log.read_bytes().split(b"\0")[:-1], expected)
        self.assertEqual(list(installed.rglob("*.desktop")), [desktop])

    def test_launcher_in_an_ordinary_prefix(self):
        self.check_launcher(self.root / "ordinary")

    def test_launcher_with_shell_and_sed_characters_in_prefix(self):
        self.check_launcher(self.root / "apps & games|with 'quotes\" $cash`and\\slashes")

    def test_literal_percent_codes_in_prefix_do_not_consume_the_image_argument(self):
        self.check_launcher(self.root / "apps%f-%F-%%")

    def test_equal_sign_in_prefix_is_passed_as_a_command_argument(self):
        self.check_launcher(self.root / "apps=local")

    def test_relative_prefix_is_resolved_before_writing_the_launcher(self):
        self.check_launcher(Path("relative apps"))

    def test_wrapper_keeps_shell_syntax_and_unicode_literal(self):
        self.check_launcher(self.root / 'apps=\u00e9%f $(touch INJECTED);`touch INJECTED`"\\')
        self.assertFalse((self.archive / "INJECTED").exists())

    def test_explicit_root_prefix_is_preserved_in_dry_run(self):
        result = self.install("/", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Installing the program to /\n", result.stdout)

    def test_dry_run_creates_no_installation(self):
        prefix = self.root / "dry & run"
        result = self.install(prefix, "--dry-run")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(prefix.exists())

    def test_prefix_is_resolved_without_gnu_readlink(self):
        # BusyBox's readlink has -f but not -m.
        real = shutil.which("readlink")
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "readlink").write_text(
            '#!/bin/sh\ncase $1 in -m) echo "readlink: unrecognized option: m" >&2; exit 1 ;; esac\n'
            f'exec "{real}" "$@"\n')
        (tools / "readlink").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        self.check_launcher(Path("relative apps/not there yet/deeper/"))

    def test_desktop_entry_that_cannot_be_pointed_at_the_program_fails_the_install(self):
        entry = self.archive / "any2odyssey.desktop"
        entry.write_text(entry.read_text().replace("Exec=any2odyssey %f", "Exec=/usr/bin/any2odyssey %f"))
        prefix = self.root / "prefix"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("desktop entry", result.stderr)
        self.assertFalse((prefix / "share/applications/any2odyssey.desktop").exists())

    def test_the_one_internal_windows_drive_is_used_with_yes(self):
        login = pwd.getpwuid(os.getuid()).pw_name
        drive = self.windows_drive(f"run/media/{login}/Win Drive", self.block_device("a2ofix", "pci0000:00/ata1"))
        # Without USER the script must ask the system who is running it.
        self.env.pop("USER", None)
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.setup_ran_with(), [str(drive)], result.stdout + result.stderr)

    def test_usb_drive_does_not_displace_the_internal_one(self):
        login = pwd.getpwuid(os.getuid()).pw_name
        stick = self.windows_drive(f"run/media/{login}/STICK", self.block_device("a2ostick", "pci0000:00/usb2/2-1"))
        drive = self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"))
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"not used: {stick} (a removable drive)", result.stdout)
        self.assertEqual(self.setup_ran_with(), [str(drive)], result.stdout + result.stderr)

    def test_removable_drives_are_not_used_unasked(self):
        drives = {
            "usb": self.windows_drive("media/usb", self.block_device("a2ostick", "pci0000:00/usb2/2-1")),
            "flagged": self.windows_drive("media/flagged", self.block_device("a2oflag", "pci0000:00/ata3", removable="1")),
            # A card in a built-in reader: the kernel calls the disk fixed, the card says what it is.
            "card": self.windows_drive("media/card", self.block_device("a2ocard", "pci0000:00/mmc0", card="SD")),
            # An encrypted or mapped volume is what the device under it is.
            "mapped": self.windows_drive("mnt/mapped", self.block_device(
                "a2omap", "virtual", under=[self.block_device("a2olower", "pci0000:00/usb3/3-2")])),
        }
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for drive in drives.values():
            self.assertIn(f"not used: {drive} (a removable drive)", result.stdout)
        self.assertIn("--windows-root", result.stdout)
        self.assertIsNone(self.setup_ran_with())

    def test_thunderbolt_enclosure_is_not_used_unasked(self):
        # A Thunderbolt enclosure tunnels PCIe: its drive says removable=0, carries no USB or SD marker
        # and sits in the ordinary PCI tree. The kernel says "removable" on the PCI device behind the
        # external-facing port. --yes must not take such a drive unasked.
        bus = "pci0000:00/0000:00:07.0/0000:03:00.0/0000:04:00.0/nvme/nvme1"
        drive = self.windows_drive("media/tb", self.block_device("a2otb", bus))
        (self.system / "sys/devices/pci0000:00/0000:00:07.0/0000:03:00.0/removable").write_text("removable\n")
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("could not tell that it is on a drive inside this machine", result.stdout)
        self.assertIn(f"--windows-root '{drive}'", result.stdout)
        self.assertIsNone(self.setup_ran_with())

    def test_a_pci_device_the_kernel_calls_fixed_is_a_drive_of_this_machine(self):
        bus = "pci0000:00/0000:00:01.0/0000:01:00.0/nvme/nvme0"
        drive = self.windows_drive("mnt/windows", self.block_device("a2onvme", bus))
        (self.system / "sys/devices/pci0000:00/0000:00:01.0/0000:01:00.0/removable").write_text("fixed\n")
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.setup_ran_with(), [str(drive)], result.stdout + result.stderr)

    def test_windows_on_soldered_emmc_is_a_drive_of_this_machine(self):
        drive = self.windows_drive("mnt/windows", self.block_device("a2oemmc", "platform/sdhci/mmc0", card="MMC"))
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.setup_ran_with(), [str(drive)], result.stdout + result.stderr)

    def test_ntfs_3g_mount_of_an_internal_drive_is_used(self):
        drive = self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"), fstype="fuseblk")
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.setup_ran_with(), [str(drive)], result.stdout + result.stderr)

    def test_user_file_system_that_names_an_internal_device_is_not_believed(self):
        # Any user's FUSE program chooses the source the mount table shows, and the owners of its files.
        self.block_device("a2ofix", "pci0000:00/nvme0")
        for fstype in ["fuse.lookalike", "fuse"]:
            with self.subTest(fstype=fstype):
                self.mounts = ["rootfs / rootfs rw 0 0"]
                drive = self.windows_drive(f"mnt/{fstype}", "a2ofix1", fstype=fstype)
                result = self.prepare_odyssey("--yes")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"--windows-root '{drive}'", result.stdout)
                self.assertIsNone(self.setup_ran_with())
                shutil.rmtree(drive)

    def test_named_windows_root_is_taken_as_given(self):
        stick = self.windows_drive("media/usb", self.block_device("a2ostick", "pci0000:00/usb2/2-1"))
        self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"))
        result = self.prepare_odyssey("--yes", "--windows-root", f"{stick}/")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.setup_ran_with(), [str(stick)], result.stdout + result.stderr)

    def test_several_windows_drives_are_listed_and_none_is_chosen(self):
        first = self.windows_drive("mnt/first", self.block_device("a2oone", "pci0000:00/ata1"))
        second = self.windows_drive("mnt/second", self.block_device("a2otwo", "pci0000:00/ata2"))
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for drive in (first, second):
            self.assertIn(f"       {drive}\n", result.stdout)
        self.assertIn("--windows-root", result.stdout)
        self.assertIsNone(self.setup_ran_with())

    def test_folder_without_a_windows_system_folder_is_not_a_windows_drive(self):
        folder = self.windows_drive("mnt/backup", self.block_device("a2ofix", "pci0000:00/ata1"), system_folder=None)
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"not used: {folder} (no Windows system folder", result.stdout)
        self.assertIsNone(self.setup_ran_with())

    def test_drive_of_unknown_origin_must_be_named(self):
        # Not in the mount table under a device: a network share, or a file system this cannot identify.
        drive = self.windows_drive("mnt/share")
        self.mounts.append(f"//server/share {drive} cifs rw 0 0")
        self.write_mounts()
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"--windows-root '{drive}'", result.stdout)
        self.assertIsNone(self.setup_ran_with())
        # Asked instead of refused without --yes; nobody answers here, so it still does not run.
        result = self.prepare_odyssey()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"could not tell that {drive} is on a drive inside this machine", result.stdout)
        self.assertIsNone(self.setup_ran_with())

    @unittest.skipUnless(os.geteuid() == 0, "needs root to give the files to another user")
    def test_drive_with_another_users_files_is_not_used(self):
        drive = self.windows_drive("mnt/theirs", self.block_device("a2ofix", "pci0000:00/ata1"))
        os.chown(drive / SERVICE, 65534, 65534)
        result = self.prepare_odyssey("--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"not used: {drive} (its files belong to another user)", result.stdout)
        self.assertIsNone(self.setup_ran_with())

    def test_stand_in_root_never_reaches_a_command_run_as_root(self):
        # The variable comes from the environment: what it names must not be handed to sudo, and udevadm
        # acts on the real system whatever stands in for /. The udev step and its removal run all the
        # same, on the stand-in's rules folder. (Up to 1.0.0 that folder was the real /etc/udev/rules.d in
        # a test run too and the step was switched off: this test looked at a file the script never came
        # near, and its removal half ran only on a machine that has the real rules installed.)
        tools = self.root / "tools"
        tools.mkdir()
        called = self.root / "root-argv"
        for name in ("sudo", "udevadm"):
            (tools / name).write_text(f'#!/bin/sh\necho "{name} $*" >> "{called}"\n')
            (tools / name).chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        real = Path("/etc/udev/rules.d/70-any2odyssey-lens.rules")
        before = (real.read_bytes(), real.stat().st_mtime_ns) if real.exists() else None
        rules = self.system / "etc/udev/rules.d/70-any2odyssey-lens.rules"
        rules.parent.mkdir(parents=True)
        rules.write_text("# the rules of an earlier version\n")
        (self.archive / "wine-lens" / "70-any2odyssey-lens.rules").write_text("# the rules\n")
        prefix = self.root / "prefix"
        flags = ["--prefix", str(prefix), "--no-model", "--no-odyssey"]
        # Nobody answers the question: the file stays as it is.
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("A2O_INSTALL_TEST_ROOT is set", result.stdout)
        self.assertEqual(rules.read_text(), "# the rules of an earlier version\n")
        result = self.run_installer(*flags, "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(rules.read_text(), "# the rules\n")
        self.assertEqual(rules.stat().st_mode & 0o777, 0o644)
        self.assertIn("would run: udevadm control --reload\n", result.stdout)
        # The link to the lens board is waited for: step 5 looks for it right after this one.
        self.assertIn("would run: udevadm trigger --subsystem-match=tty\n   would run: udevadm settle --timeout=5\n",
                      result.stdout)
        result = self.run_installer(*flags, "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("udev rules for the Odyssey 3D\n   already installed\n", result.stdout)
        # The removal: asked about, and with nobody to answer the rules stay.
        result = self.run_installer("--prefix", str(prefix), "--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(rules.is_file(), "the rules were removed although nobody agreed to it")
        result = self.run_installer("--prefix", str(prefix), "--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(rules.exists(), "the rules are still there")
        self.assertIn("would run: udevadm control --reload\n", result.stdout)
        # Where a distribution's package has the rules, none are put beside them.
        packaged = self.system / "usr/lib/udev/rules.d/70-any2odyssey-lens.rules"
        packaged.parent.mkdir(parents=True)
        packaged.write_text("# the package's rules\n")
        result = self.run_installer(*flags, "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("installed by your distribution's package", result.stdout)
        self.assertFalse(rules.exists())
        self.assertFalse(called.exists(), called.read_text() if called.exists() else "")
        after = (real.read_bytes(), real.stat().st_mtime_ns) if real.exists() else None
        self.assertEqual(after, before, "the real rules folder was touched")

    def test_a_webcam_that_is_there_is_taken_out_of_power_saving_with_the_rules(self):
        # The rule acts when the camera appears; for one that is connected already the step sets it now,
        # and says what a camera that has been in power saving needs. Looked for under the stand-in too.
        camera = self.system / "sys/bus/usb/devices/1-2"
        (camera / "power").mkdir(parents=True)
        (camera / "idVendor").write_text("04e8\n")
        (camera / "idProduct").write_text("20d7\n")
        (camera / "power/control").write_text("auto\n")
        (camera / "power/runtime_status").write_text("suspended\n")
        (self.system / "etc/udev/rules.d").mkdir(parents=True)
        (self.archive / "wine-lens" / "70-any2odyssey-lens.rules").write_text("# the rules\n")
        result = self.run_installer("--prefix", str(self.root / "prefix"), "--no-model", "--no-odyssey", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((camera / "power/control").read_text(), "on\n")
        self.assertIn("the Odyssey's webcam has been in USB power saving", result.stdout)

    def scaler_fixture(self):
        """The archive with the scaler's rule, a rules folder, and (returned) the Wine side's folder."""
        (self.archive / "wine-lens" / "71-any2odyssey-scaler.rules").write_text("# the scaler's rule\n")
        (self.system / "etc/udev/rules.d").mkdir(parents=True)
        side = self.root / "data/wine-lens"
        return side, self.system / "etc/udev/rules.d/71-any2odyssey-scaler.rules"

    def test_enabling_the_scaler_does_not_write_through_its_marker(self):
        side, _ = self.scaler_fixture()
        side.mkdir(parents=True)
        (side / "any2odyssey-weaver").touch()
        target = self.root / "other-file"
        target.write_text("keep these bytes")
        marker = side / "scaler.on"
        marker.symlink_to(target)
        for existing in [True, False]:
            if not existing:
                target.unlink()
            result = self.install(self.root / "prefix", "--scaler")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertTrue(marker.exists())
            if existing:
                self.assertEqual(target.read_text(), "keep these bytes")
            else:
                self.assertFalse(target.exists())

    def test_the_scaler_step_is_done_only_when_asked_for_and_undone_when_asked(self):
        side, rule = self.scaler_fixture()
        flags = ["--prefix", str(self.root / "prefix"), "--no-deps", "--no-model", "--no-odyssey"]
        (side / "build").mkdir(parents=True)
        (side / "any2odyssey-weaver").touch()
        (side / "build/any2odyssey-scaler").touch()
        (side / "build/any2odyssey-scaler").chmod(0o755)
        # Without the option, and with --yes, which agrees to the ordinary steps only: nothing of it is done,
        # and nothing is said of it (no question either: the script has none to ask about this).
        for extra in ([], ["--yes"]):
            result = self.run_installer(*flags, *extra)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotIn("== 6.", result.stdout)
            self.assertNotIn("scaler", (result.stdout + result.stderr).lower())
            self.assertFalse(rule.exists(), result.stdout)
            self.assertFalse((side / "scaler.on").exists(), result.stdout)
        script = (self.archive / "install.sh").read_text()
        asked = [line for line in script.splitlines() if "scaler" in line.lower() and ' ask "' in line]
        self.assertEqual(len(asked), 1, asked)  # (the one that asks about removing the rule)
        self.assertIn("Remove the scaler's udev rule", asked[0])
        # --dry-run says what it would do and does none of it.
        result = self.run_installer(*flags, "--scaler", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"would make: {side}/scaler.on", result.stdout)
        self.assertFalse(rule.exists() or (side / "scaler.on").exists(), result.stdout)
        # Asked for: the rule, reloaded and not triggered, and the file the weaver looks for.
        result = self.run_installer(*flags, "--scaler")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(rule.read_text(), "# the scaler's rule\n")
        self.assertTrue((side / "scaler.on").is_file())
        step = result.stdout.split("== 6.")[1]
        self.assertIn("would run: udevadm control --reload", step)
        self.assertNotIn("trigger", step)
        self.assertIn("unplugged and plugged in again", step)
        self.assertNotIn("is not in", step)  # (the program is built)
        # A later run leaves it as it is, and says how to switch it off.
        result = self.run_installer(*flags)
        self.assertIn("== 6. The scaler's 3D mode (experimental)", result.stdout)
        self.assertIn("already switched on (--no-scaler switches it off)", result.stdout)
        self.assertNotIn("udev rule in", result.stdout)
        # A rule that is not this version's, or gone: said, and left as it is until --scaler is given again.
        for change in (lambda: rule.write_text("# the rule of another version\n"), rule.unlink):
            change()
            before = rule.read_text() if rule.exists() else None
            result = self.run_installer(*flags, "--yes")
            self.assertIn("already switched on", result.stdout)
            self.assertIn("is missing or is not this version's", result.stdout)
            self.assertEqual(rule.read_text() if rule.exists() else None, before)
            self.assertNotIn("is not this version's", self.run_installer(*flags, "--no-udev").stdout)
        result = self.run_installer(*flags, "--scaler")
        self.assertEqual(rule.read_text(), "# the scaler's rule\n", result.stdout)
        # Switched off: the weaver's file goes, the rule stays for --uninstall.
        result = self.run_installer(*flags, "--no-scaler")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((side / "scaler.on").exists())
        self.assertTrue(rule.is_file())
        self.assertIn("it was not switched on", self.run_installer(*flags, "--no-scaler").stdout)
        result = self.run_installer("--prefix", str(self.root / "prefix"), "--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(rule.exists(), result.stdout)

    def test_removing_the_scalers_rule_switches_the_scaler_off_in_a_wine_side_that_stays(self):
        side, rule = self.scaler_fixture()
        prefix = str(self.root / "prefix")
        side.mkdir(parents=True)
        (side / "any2odyssey-weaver").touch()
        result = self.run_installer("--prefix", prefix, "--no-deps", "--no-model", "--no-odyssey", "--scaler")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(rule.is_file() and (side / "scaler.on").is_file(), result.stdout)
        # Installed from a distribution's package as well: its program uses the same Wine side, which stays.
        (self.system / "usr/bin").mkdir(parents=True, exist_ok=True)
        (self.system / "usr/bin/any2odyssey-setup").touch()
        # --dry-run names both and removes neither.
        result = self.run_installer("--prefix", prefix, "--uninstall", "--yes", "--dry-run")
        self.assertIn(f"would run: rm -f {side}/scaler.on", result.stdout)
        self.assertTrue(rule.is_file() and (side / "scaler.on").is_file(), result.stdout)
        result = self.run_installer("--prefix", prefix, "--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(rule.exists(), result.stdout)
        self.assertTrue((side / "any2odyssey-weaver").exists(), result.stdout)
        # Without the rule the command cannot be sent: the weaver is not left trying at every picture.
        self.assertFalse((side / "scaler.on").exists(), result.stdout)

    def test_the_scaler_step_says_what_is_missing_and_switches_nothing_on_without_a_wine_side(self):
        side, rule = self.scaler_fixture()
        flags = ["--prefix", str(self.root / "prefix"), "--no-deps", "--no-model", "--no-odyssey", "--scaler"]
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Wine side is not prepared (step 5)", result.stdout + result.stderr)
        self.assertFalse(rule.exists() or side.exists(), result.stdout)
        # A Wine side an earlier version made has no any2odyssey-scaler: switched on, and told to set up again.
        side.mkdir(parents=True)
        (side / "any2odyssey-weaver").touch()
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"any2odyssey-scaler is not in {side}/build yet", result.stdout + result.stderr)
        self.assertTrue((side / "scaler.on").is_file() and rule.is_file())
        # --no-udev: the file for the weaver, and no rule.
        rule.unlink()
        result = self.run_installer(*flags, "--no-udev")
        self.assertIn("the udev rule is not installed (--no-udev)", result.stdout)
        self.assertFalse(rule.exists())

    def test_empty_windows_root_is_rejected(self):
        for root in ["", "/"]:
            with self.subTest(root=root):
                result = self.prepare_odyssey("--yes", "--windows-root", root)
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("--windows-root", result.stderr)

    def test_uninstall_stops_the_serial_port_keeper_and_only_in_its_own_wine_prefix(self):
        wine_lens = Path(self.env["ANY2ODYSSEY_DATA_DIR"]) / "wine-lens"
        (wine_lens / "tools").mkdir(parents=True)
        keeper_script = wine_lens / "tools" / "noxon.sh"
        keeper_script.write_text("#!/bin/sh\nwhile :; do sleep 0.05; done\n")
        keeper_script.chmod(0o755)
        keeper = subprocess.Popen([str(keeper_script)], start_new_session=True)
        self.addCleanup(keeper.wait)
        self.addCleanup(keeper.kill)
        # A number noted before a restart can belong to anything by now.
        bystander = subprocess.Popen(["sleep", "30"])
        self.addCleanup(bystander.wait)
        self.addCleanup(bystander.kill)
        runtime = self.root / "runtime"
        runtime.mkdir()
        (runtime / "any2odyssey-noxon.pid").write_text(f"{keeper.pid}\n")
        (wine_lens / "any2odyssey-noxon.pid").write_text(f"{bystander.pid}\n")
        # wineserver -k without the prefix would end the programs of the user's default prefix.
        tools = self.root / "tools"
        tools.mkdir()
        served = self.root / "wineserver-prefix"
        (tools / "wineserver").write_text(f'#!/bin/sh\nprintf "%s %s" "$WINEPREFIX" "$*" > "{served}"\n')
        (tools / "wineserver").chmod(0o755)
        self.env.update(XDG_RUNTIME_DIR=str(runtime), PATH=f"{tools}{os.pathsep}{self.env['PATH']}")
        result = self.run_installer("--prefix", str(self.root / "prefix"), "--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(keeper.wait(timeout=5), -15)
        self.assertIsNone(bystander.poll())
        self.assertFalse((runtime / "any2odyssey-noxon.pid").exists())
        self.assertFalse(wine_lens.exists())
        self.assertEqual(served.read_text(), f"{wine_lens / 'prefix'} -k")

    def two_installations(self, prefix):
        """One under `prefix` and one in the usual place of a stand-in home; returns the two outputs."""
        home = self.root / "home"
        home.mkdir()
        self.env["HOME"] = str(home)
        flags = ["--no-deps", "--no-udev", "--no-model", "--no-odyssey"]
        usual = self.run_installer(*flags)
        self.assertEqual(usual.returncode, 0, usual.stdout + usual.stderr)
        self.assertTrue((home / ".local/bin/any2odyssey").is_file())
        named = self.run_installer("--prefix", str(prefix), *flags)
        self.assertEqual(named.returncode, 0, named.stdout + named.stderr)
        self.assertTrue((prefix / "bin/any2odyssey").is_file())
        return named, usual

    def removal_command(self, result):
        lines = [line for line in result.stdout.splitlines() if line.startswith("To remove it later: ")]
        self.assertEqual(len(lines), 1, result.stdout)
        return lines[0].removeprefix("To remove it later: ")

    def assert_removed(self, prefix):
        for left in ["bin/any2odyssey", "share/any2odyssey", "share/doc/any2odyssey",
                     "share/applications/any2odyssey.desktop", "share/icons/hicolor/256x256/apps/any2odyssey.png"]:
            self.assertFalse((prefix / left).exists(), f"{prefix / left} is still there")

    def test_the_removal_command_it_prints_removes_the_installation_it_made(self):
        for name in ["opt", "apps & games with 'quotes\" $cash`and\\slashes"]:
            with self.subTest(prefix=name):
                prefix = self.root / name
                named, usual = self.two_installations(prefix)
                home = Path(self.env["HOME"])
                self.assertEqual(self.removal_command(usual), f"{home}/.local/share/any2odyssey/install.sh --uninstall")
                # As a shell reads the line, whatever the prefix has in it.
                words = shlex.split(self.removal_command(named))
                self.assertEqual(words, [f"{prefix}/share/any2odyssey/install.sh", "--uninstall", "--prefix", str(prefix)])
                result = subprocess.run([*SHELL, *words], cwd=self.root, env=self.env, text=True,
                                        capture_output=True, timeout=30, stdin=subprocess.DEVNULL)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assert_removed(prefix)
                self.assertTrue((home / ".local/bin/any2odyssey").is_file(), "the other installation was removed")
                shutil.rmtree(home)

    def test_the_removal_says_that_the_runtime_for_tensorrt_stays(self):
        # 2.8 GB that depth-runtime/setup.sh put into the data folder: the last line named the settings
        # and the depth model only.
        prefix = self.root / "prefix"
        data = Path(self.env["ANY2ODYSSEY_DATA_DIR"])
        for there in [False, True]:
            with self.subTest(runtime=there):
                self.assertEqual(self.install(prefix).returncode, 0)
                if there:
                    (data / "depth-runtime").mkdir(parents=True)
                result = self.run_installer("--uninstall", "--prefix", str(prefix))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(f"rm -r {data}/depth-runtime {data}/depth-engines\n" in result.stdout, there, result.stdout)
                self.assertEqual((data / "depth-runtime").is_dir(), there)

    def test_the_installed_copy_removes_the_installation_it_is_part_of(self):
        # Without --prefix it used to look in ~/.local wherever it was: nothing of its own was removed,
        # and an installation there was.
        prefix = self.root / "opt with space"
        self.two_installations(prefix)
        home = Path(self.env["HOME"])
        for installed in [prefix, home / ".local"]:
            self.assertTrue((home / ".local/bin/any2odyssey").is_file(), "the other installation was removed")
            result = subprocess.run([*SHELL, str(installed / "share/any2odyssey/install.sh"), "--uninstall"],
                                    cwd=self.root, env=self.env, text=True, capture_output=True, timeout=30,
                                    stdin=subprocess.DEVNULL)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn(f"Removing Any2Odyssey from {installed}\n", result.stdout)
            self.assert_removed(installed)

    def test_a_packages_copy_run_by_its_own_name_removes_nothing_of_the_package(self):
        # A distribution's package has the script at <prefix>/share/any2odyssey too, and any2odyssey-setup
        # (which says --packaged) to run it. Run directly it took /usr for its own installation and, as
        # root, removed the package's program, desktop entry, icon, documents and itself.
        usr = self.root / "usr"
        kept = ["bin/any2odyssey", "bin/any2odyssey-setup", "share/any2odyssey/install.sh",
                "share/any2odyssey/wine-lens/setup.sh", "share/doc/any2odyssey/README.md",
                "share/applications/any2odyssey.desktop", "share/icons/hicolor/256x256/apps/any2odyssey.png"]
        for name in kept:
            (usr / name).parent.mkdir(parents=True, exist_ok=True)
            (usr / name).write_text("the package's\n")
        shutil.copyfile(LINUX / "install.sh", usr / "share/any2odyssey/install.sh")
        home = self.root / "home"
        home.mkdir()
        self.env["HOME"] = str(home)
        result = subprocess.run([*SHELL, str(usr / "share/any2odyssey/install.sh"), "--uninstall"],
                                cwd=self.root, env=self.env, text=True, capture_output=True, timeout=30,
                                stdin=subprocess.DEVNULL)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("remove it with the package manager", result.stdout)
        for name in kept:
            self.assertTrue((usr / name).is_file(), f"{usr / name} was removed")

    def test_the_installed_readme_has_everything_it_links_to(self):
        # 0.9.1 installed README.md with two of the four documents it links to and none of its pictures.
        linked = ["docs/LENS-SWITCH.md", "docs/TESTING.md", "docs/assets/controls-light.png",
                  "installer/README.md", "LICENSE"]
        for name in linked:
            (self.archive / name).parent.mkdir(parents=True, exist_ok=True)
            (self.archive / name).write_text("a document\n")
        # README.md's first picture is written as HTML, and 0.9.2 still installed the page without it.
        pictured = "assets/Any2Odyssey-wordmark.png"
        (self.archive / pictured).parent.mkdir()
        (self.archive / pictured).write_bytes(b"a picture")
        (self.archive / "README.md").write_text(
            f'<p align="center"><img src="{pictured}" alt="Any2Odyssey" width="520" /></p>\n'
            '<a href="https://example.org/">elsewhere</a> <a href="#usage">below</a>\n'
            + "".join(f"[{name}]({name})\n" for name in linked) + "[elsewhere](https://example.org/a.md)\n")
        prefix = self.root / "prefix"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        documents = prefix / "share/doc/any2odyssey"
        for name in ["README.md", pictured, *linked]:
            self.assertTrue((documents / name).is_file(), f"{name} was not installed")
        # The check the package steps run agrees, and notices a link that leads nowhere.
        check = [*SHELL, str(LINUX.parents[1] / "scripts" / "check-doc-links.sh"), str(documents)]
        result = subprocess.run(check, text=True, capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        (documents / "docs/TESTING.md").unlink()
        result = subprocess.run(check, text=True, capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("README.md links to docs/TESTING.md", result.stderr)
        (documents / "docs/TESTING.md").write_text("a document\n")
        (documents / pictured).unlink()
        result = subprocess.run(check, text=True, capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"README.md links to {pictured}", result.stderr)
        result = self.run_installer("--prefix", str(prefix), "--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_removed(prefix)

    def test_document_links_must_resolve_inside_the_package(self):
        documents = self.root / "docs"
        nested = documents / "nested"
        nested.mkdir(parents=True)
        (documents / "asset").touch()
        (self.root / "outside").touch()
        (documents / "linked").symlink_to(self.root / "outside")
        doc = nested / "README.md"
        check = [*SHELL, str(LINUX.parents[1] / "scripts/check-doc-links.sh"), str(documents)]
        for target, code in [("../asset", 0), ("../../outside", 1), ("../linked", 1), ("../absent", 1)]:
            doc.write_text(f"[asset]({target})")
            result = subprocess.run(check, capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, code, f"{target}: {result.stderr}")
        # The Arch package's license files are links out of the documents' folder into another folder of
        # the package: the package's folder is named then, and what leaves that one is still refused.
        for target, package, code in [("../linked", self.root, 0), ("../../outside", self.root, 0),
                                      ("../absent", self.root, 1), ("../linked", documents, 1)]:
            doc.write_text(f"[asset]({target})")
            result = subprocess.run([*check, str(package)], capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, code, f"{target} in {package}: {result.stderr}")
        # A link to a link that leads nowhere is a link that leads nowhere.
        (documents / "linked").unlink()
        (documents / "linked").symlink_to(self.root / "absent")
        doc.write_text("[asset](../linked)")
        result = subprocess.run([*check, str(self.root)], capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 1, result.stderr)

    def test_uninstall_refreshes_the_caches_the_installation_wrote(self):
        # The released 0.9.1 archive left share/applications/mimeinfo.cache naming any2odyssey.desktop
        # as the program for PNG, JPEG and BMP files after the entry itself was removed.
        if not shutil.which("update-desktop-database"):
            self.skipTest("update-desktop-database (desktop-file-utils) is not installed")
        prefix = self.root / "prefix"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        cache = prefix / "share/applications/mimeinfo.cache"
        self.assertIn("any2odyssey.desktop", cache.read_text())
        # A dry run changes nothing.
        result = self.run_installer("--prefix", str(prefix), "--uninstall", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("any2odyssey.desktop", cache.read_text())
        result = self.run_installer("--prefix", str(prefix), "--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_removed(prefix)
        self.assertNotIn("any2odyssey", cache.read_text())

    def test_no_icon_cache_is_made_where_there_was_none(self):
        # Up to 1.0.0 the installer ran gtk-update-icon-cache on <prefix>/share/icons/hicolor whatever
        # was there: in ~/.local, where there usually is no cache, that made one, --uninstall left it,
        # and GTK then missed the icons other programs added later. A cache that is there is refreshed.
        tools = self.root / "tools"
        tools.mkdir()
        called = self.root / "icon-cache-argv"
        (tools / "gtk-update-icon-cache").write_text(
            f'#!/bin/sh\necho "$*" >> "{called}"\nfor last; do :; done\necho made > "$last/icon-theme.cache"\n')
        (tools / "gtk-update-icon-cache").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        prefix = self.root / "prefix"
        icons = prefix / "share/icons/hicolor"
        cache = icons / "icon-theme.cache"
        long_ago = 1_000_000_000

        def run_and_see(*arguments):
            """Run with the icons folder's time set back; returns whether the run set it anew."""
            if icons.is_dir():
                os.utime(icons, (long_ago, long_ago))
            result = self.run_installer("--prefix", str(prefix), *arguments)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return icons.stat().st_mtime > long_ago + 1

        installing = ["--no-deps", "--no-udev", "--no-model", "--no-odyssey"]
        run_and_see(*installing)
        self.assertTrue(run_and_see(*installing), "GTK is not told to look at the icons again")
        self.assertFalse(run_and_see("--uninstall", "--dry-run"), "a dry run changed something")
        self.assertTrue(run_and_see("--uninstall"), "GTK is not told to look at the icons again")
        self.assertFalse(cache.exists(), "an icon cache was made where there was none")
        self.assertFalse(called.exists(), called.read_text() if called.exists() else "")
        # With a cache there, as a system-wide prefix has it: made again by both.
        for arguments in (installing, ["--uninstall"]):
            cache.write_text("as it was\n")
            run_and_see(*arguments)
            self.assertEqual(cache.read_text(), "made\n")
        self.assertEqual(called.read_text(), f"-q -t {icons}\n" * 2)

    def usual_place(self):
        """A stand-in home with nothing naming another data folder: ~/.local/share/any2odyssey is then
        both where the installer keeps its own files and the program's data folder."""
        home = self.root / "home"
        home.mkdir()
        self.env["HOME"] = str(home)
        for name in ["ANY2ODYSSEY_DATA_DIR", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"]:
            self.env.pop(name, None)
        return home, home / ".local/share/any2odyssey"

    def wine_side(self, data):
        """What setup.sh and the program leave in the data folder; returns the files that must stay."""
        kept = [data / "settings.json", data / "models/depth-anything-v2-small.onnx",
                data / "wine-lens/prefix/system.reg", data / "wine-lens/build/a2ousb.sys",
                data / "wine-lens/camera.secret", data / "wine-lens/tools/tracking.sh"]
        for file in kept:
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text("kept\n")
        return kept

    def test_in_the_usual_place_the_setup_is_not_kept_where_the_wine_side_is_built(self):
        # 0.9.1 kept its copy of wine-lens in <data folder>/wine-lens, which is where setup.sh builds:
        # setup.sh then failed at the end copying its tools onto themselves, installing again (an update)
        # removed the Wine prefix with the copy of Leia's runtime, and --uninstall removed the whole data
        # folder while saying that the settings and the depth model stay.
        home, data = self.usual_place()
        self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"))
        (self.system / "dev/odyssey-lens").touch()
        flags = ["--no-deps", "--no-udev", "--no-model"]
        result = self.run_installer(*flags, "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIsNotNone(self.setup_ran_with(), result.stdout + result.stderr)
        self.assertTrue((data / "wine-lens-setup/setup.sh").is_file())
        self.assertFalse((data / "wine-lens").exists(), "the setup's files are where the Wine side is built")
        self.assertIn(f"{data}/install.sh --uninstall", result.stdout)
        kept = self.wine_side(data)
        # An update: the same again from a newer archive, here without the Odyssey 3D step.
        result = self.run_installer(*flags, "--no-odyssey")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for file in kept:
            self.assertTrue(file.is_file(), f"installing again removed {file}")
        # Nobody answers the question about the Wine side: it stays, and so does the rest of the data.
        result = subprocess.run([*SHELL, str(data / "install.sh"), "--uninstall"], cwd=self.root, env=self.env,
                                text=True, capture_output=True, timeout=30, stdin=subprocess.DEVNULL)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for file in kept:
            self.assertTrue(file.is_file(), f"--uninstall removed {file}")
        self.assertFalse((data / "install.sh").exists())
        self.assertFalse((data / "wine-lens-setup").exists())
        self.assertFalse((home / ".local/bin/any2odyssey").exists())
        # Answered with yes, the Wine side goes and nothing else of the data does.
        result = self.run_installer("--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((data / "wine-lens").exists())
        for file in kept[:2]:
            self.assertTrue(file.is_file(), f"--uninstall --yes removed {file}")

    def test_the_setup_0_9_1_left_in_the_data_folder_goes_and_a_wine_side_built_there_stays(self):
        home, data = self.usual_place()
        old = data / "wine-lens"
        (old / "tools").mkdir(parents=True)
        (old / "setup.sh").write_text("#!/bin/sh\n")
        (old / "tools/tracking.sh").write_text("#!/bin/sh\n")
        flags = ["--no-deps", "--no-udev", "--no-model", "--no-odyssey"]
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(old.exists(), "the earlier version's copy of the setup is still there")
        # The same with a Wine side that 0.9.1's setup.sh built before it failed.
        (old / "prefix").mkdir(parents=True)
        (old / "setup.sh").write_text("#!/bin/sh\n")
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((old / "prefix").is_dir())
        result = self.run_installer("--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((old / "prefix").is_dir())
        # Without anything else in it, the folder itself goes with the installation.
        shutil.rmtree(old)
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        result = self.run_installer("--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(data.exists())

    def test_the_setup_files_0_9_1_left_among_a_wine_side_it_built_go_by_name(self):
        # Seen on a real 0.9.1 installation updated to 0.9.2: setup.sh, src and tests of 0.9.1 stayed in
        # the Wine side for good. That setup.sh, run again, rebuilds the old stand-ins into the prefix and
        # stops where it always did.
        home, data = self.usual_place()
        old = data / "wine-lens"
        kept = self.wine_side(data) + [old / "tools/ensure-stack.sh", old / "any2odyssey-lens-helper",
                                       old / "stack.lock"]
        gone = [old / "setup.sh", old / "src/a2ocam.c", old / "tests/test-noxon.py", old / "README.md",
                old / "LICENSE-MIT", old / "70-any2odyssey-lens.rules", old / "tools/mkboard.py"]
        flags = ["--no-deps", "--no-udev", "--no-model", "--no-odyssey"]

        def as_0_9_1_left_it():
            for file in kept + gone:
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_text("#!/bin/sh\n")

        for arguments in [flags, ["--uninstall"]]:
            with self.subTest(arguments=arguments):
                as_0_9_1_left_it()
                result = self.run_installer(*arguments, "--dry-run")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                for file in kept + gone:
                    self.assertTrue(file.is_file(), f"--dry-run removed {file}")
                result = self.run_installer(*arguments)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                for file in kept:
                    self.assertTrue(file.is_file(), f"{file} is the Wine side's and was removed")
                for file in gone:
                    self.assertFalse(file.exists(), f"{file} of the earlier version is still there")
                self.assertFalse((old / "src").exists())
                self.assertFalse((old / "tests").exists())

    def test_the_installed_copy_removes_the_program_when_share_is_a_link_to_another_place(self):
        # ~/.local/share kept on another drive: the script found itself where the link leads, took the
        # folder above that for the installation and left ~/.local/bin/any2odyssey behind, saying nothing.
        home, data = self.usual_place()
        elsewhere = self.root / "other drive"
        (elsewhere / "share").mkdir(parents=True)
        (elsewhere / "bin").mkdir()
        (elsewhere / "bin/any2odyssey").write_text("not this installation's\n")
        (home / ".local").mkdir()
        (home / ".local/share").symlink_to(elsewhere / "share")
        result = self.run_installer("--no-deps", "--no-udev", "--no-model", "--no-odyssey")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((home / ".local/bin/any2odyssey").is_file())
        words = shlex.split(self.removal_command(result))
        self.assertEqual(words, [f"{home}/.local/share/any2odyssey/install.sh", "--uninstall"])
        result = subprocess.run([*SHELL, *words], cwd=self.root, env=self.env, text=True,
                                capture_output=True, timeout=30, stdin=subprocess.DEVNULL)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"Removing Any2Odyssey from {home}/.local\n", result.stdout)
        self.assert_removed(home / ".local")
        self.assertEqual((elsewhere / "bin/any2odyssey").read_text(), "not this installation's\n")

    def test_the_installed_copy_called_from_where_the_link_leads_removes_the_program(self):
        # The same from inside the folder in a shell that follows links (cd -P, zsh's CHASE_LINKS): the
        # script's own name is then where the link leads too, and 0.9.3 still left the program behind.
        home, data = self.usual_place()
        elsewhere = self.root / "other drive"
        (elsewhere / "share").mkdir(parents=True)
        (home / ".local").mkdir()
        (home / ".local/share").symlink_to(elsewhere / "share")
        result = self.run_installer("--no-deps", "--no-udev", "--no-model", "--no-odyssey")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((home / ".local/bin/any2odyssey").is_file())
        environment = {name: value for name, value in self.env.items() if name != "PWD"}
        result = subprocess.run([*SHELL, "./install.sh", "--uninstall"], cwd=elsewhere / "share/any2odyssey",
                                env=environment, text=True, capture_output=True, timeout=30,
                                stdin=subprocess.DEVNULL)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"Removing Any2Odyssey from {home}/.local\n", result.stdout)
        self.assert_removed(home / ".local")

    def test_an_update_that_cannot_copy_the_program_leaves_the_one_that_is_there(self):
        # Updating 0.9.1 on a full disk: `install` had removed the old program and written 14 of 15 MB of
        # the new one, mode 600, at ~/.local/bin/any2odyssey. Here `install` fails the same way for the
        # program and for nothing else.
        prefix = self.root / "prefix"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        program = prefix / "bin/any2odyssey"
        before = program.read_bytes()
        (self.archive / "any2odyssey").write_text("#!/bin/sh\n# the next version\n" + "#" * 4096 + "\n")
        real = shutil.which("install")
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "install").write_text(
            '#!/bin/sh\nfor last; do :; done\n'
            f'case $last in */bin/*any2odyssey*) : >"{self.root}/called"; rm -f "$last"\n'
            '    head -c 100 "$2" >"$last"; chmod 600 "$last"\n'
            '    echo "install: error writing: No space left on device" >&2; exit 1 ;; esac\n'
            f'exec "{real}" "$@"\n')
        (tools / "install").chmod(0o755)
        path = self.env["PATH"]
        self.env["PATH"] = f"{tools}{os.pathsep}{path}"
        result = self.install(prefix)
        if not (self.root / "called").exists():
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.skipTest("this shell runs a built-in install, which the test cannot stand in for")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("No space left on device", result.stderr)
        self.assertEqual(program.read_bytes(), before, "the program that was installed is damaged")
        self.assertTrue(os.access(program, os.X_OK))
        self.assertEqual([entry.name for entry in (prefix / "bin").iterdir()], ["any2odyssey"])
        # With room again the update goes through and leaves nothing beside the program.
        self.env["PATH"] = path
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(program.read_bytes(), (self.archive / "any2odyssey").read_bytes())
        self.assertEqual([entry.name for entry in (prefix / "bin").iterdir()], ["any2odyssey"])

    def test_a_run_that_cannot_copy_the_program_leaves_the_copy_of_another_run(self):
        # 0.9.3 wrote every run's copy under one name, bin/.any2odyssey.new. Of two installations at the
        # same time, the one whose `install` found the name taken ("File exists") removed that file on its
        # way out, which was the other's finished copy: both stopped and no program was installed. Here the
        # first run is held just before it moves its copy into place while a second one fails that way.
        prefix = self.root / "prefix"
        tools = self.root / "tools"
        tools.mkdir()
        called = self.root / "nested install failed"
        nested = shlex.join([*SHELL, str(self.archive / "install.sh"), "--prefix", str(prefix),
                             "--no-deps", "--no-udev", "--no-model", "--no-odyssey"])
        (tools / "mv").write_text(
            '#!/bin/sh\nfor last; do :; done\n'
            f'if [ -z "${{A2O_NESTED_INSTALL:-}}" ] && [ "$last" = {shlex.quote(str(prefix / "bin/any2odyssey"))} ]; then\n'
            f'    A2O_NESTED_INSTALL=1 {nested} >/dev/null 2>&1 || : > {shlex.quote(str(called))}\nfi\n'
            f'exec {shlex.quote(shutil.which("mv"))} "$@"\n')
        (tools / "install").write_text(
            '#!/bin/sh\nfor last; do :; done\n'
            'if [ -n "${A2O_NESTED_INSTALL:-}" ]; then\n'
            '    case $last in */bin/.any2odyssey*)\n'
            '        echo "install: cannot create regular file: File exists" >&2; exit 1 ;;\n    esac\nfi\n'
            f'exec {shlex.quote(shutil.which("install"))} "$@"\n')
        for tool in ("mv", "install"):
            (tools / tool).chmod(0o755)
        self.without_locks(tools)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        result = self.install(prefix)
        if not called.exists():
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.skipTest("this shell runs a built-in mv or install, which the test cannot stand in for")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        program = prefix / "bin/any2odyssey"
        self.assertEqual(program.read_bytes(), (self.archive / "any2odyssey").read_bytes())
        self.assertTrue(os.access(program, os.X_OK))
        self.assertEqual([entry.name for entry in (prefix / "bin").iterdir()], ["any2odyssey"])

    def test_a_copy_of_the_program_left_by_a_killed_run_goes_after_a_day_and_with_uninstall(self):
        prefix = self.root / "prefix"
        long_ago = time.time() - 3 * 24 * 3600
        abandoned = [prefix / "bin/.any2odyssey.new.Ab3dE6gh1J", prefix / "bin/.any2odyssey.new"]
        fresh = prefix / "bin/.any2odyssey.new.Zy3dE6gh1J"
        (prefix / "bin").mkdir(parents=True)
        for file in [*abandoned, fresh]:
            file.write_text("half a program")
        for file in abandoned:
            os.utime(file, (long_ago, long_ago))
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(sorted(entry.name for entry in (prefix / "bin").iterdir()), [fresh.name, "any2odyssey"])
        result = self.run_installer("--prefix", str(prefix), "--uninstall", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(fresh.is_file())
        result = self.run_installer("--prefix", str(prefix), "--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(list((prefix / "bin").iterdir()), [])

    def test_failed_wait_on_busy_prefix_stops_install_and_uninstall(self):
        prefix = self.root / "prefix"
        self.assertEqual(self.install(prefix).returncode, 0)
        program = prefix / "bin/any2odyssey"
        original = program.read_bytes()
        (self.archive / "any2odyssey").write_bytes(b"updated program")
        tools = self.root / "tools"
        tools.mkdir()
        called, timed = self.root / "called", self.root / "timed"
        for name, result, note in [("flock", 1, called), ("timeout", 124, timed)]:
            tool = tools / name
            tool.write_text(f'#!/bin/sh\n: >"{note}"\nexit {result}\n')
            tool.chmod(0o755)
        path = self.env["PATH"]
        self.env["PATH"] = f"{tools}{os.pathsep}{path}"
        result = self.install(prefix)
        if not called.exists():
            # BusyBox's shell can run its own flock and timeout without looking on the PATH (Arch's does):
            # nothing was busy for those, and the installation simply succeeded.
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.skipTest("this shell runs a built-in flock, which the test cannot stand in for")
        for result in [result, self.run_installer("--prefix", str(prefix), "--uninstall")]:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("busy lock", result.stderr)
            self.assertEqual(program.read_bytes(), original)
        # The same with the real flock and a lock that is held, as another run holds it: only the five
        # minutes are stood in for.
        (tools / "flock").unlink()
        if shutil.which("flock", path=path) is None:
            return
        if not timed.exists():
            # BusyBox's shell can run its own timeout without looking on the PATH while flock is a program
            # (Debian's and Ubuntu's does: their BusyBox has no flock). The five minutes are then real:
            # the installer waited them, and this test ended in an error when its own patience was over.
            self.skipTest("this shell runs a built-in timeout: the five minutes of a real wait cannot be stood in for")
        held = os.open(prefix, os.O_RDONLY)
        try:
            fcntl.flock(held, fcntl.LOCK_EX)
            for result in [self.install(prefix), self.run_installer("--prefix", str(prefix), "--uninstall")]:
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("waiting for it to finish", result.stdout)
                self.assertIn("busy lock", result.stderr)
                self.assertEqual(program.read_bytes(), original)
        finally:
            os.close(held)
        # And with nothing in its way again, the run that was refused does its work.
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(program.read_bytes(), b"updated program")

    def test_failed_wait_without_timeout_stops_install_and_uninstall(self):
        # Where no timeout is there to bound the wait, a wait that fails stops the run as well: up to
        # 0.9.9 the run went on beside the other one "when the wait failed for any reason". 1.0.0
        # changed both ways of waiting and tried the one with timeout; this one, taken out again, was
        # noticed by no test.
        prefix = self.root / "prefix"
        self.assertEqual(self.install(prefix).returncode, 0)
        program = prefix / "bin/any2odyssey"
        original = program.read_bytes()
        (self.archive / "any2odyssey").write_bytes(b"updated program")
        tools = self.root / "tools"
        tools.mkdir()
        for folder in reversed(os.get_exec_path(self.env)):  # an earlier folder's program wins
            for tool in (Path(folder).iterdir() if Path(folder).is_dir() else []):
                if tool.name not in ("timeout", "flock"):
                    (tools / tool.name).unlink(missing_ok=True)
                    (tools / tool.name).symlink_to(tool)
        called = self.root / "called"
        (tools / "flock").write_text(f'#!/bin/sh\necho "$*" >>"{called}"\nexit 1\n')
        (tools / "flock").chmod(0o755)
        self.env["PATH"] = str(tools)
        if subprocess.run([*SHELL, "-c", "command -v timeout"], env=self.env, capture_output=True).returncode == 0:
            self.skipTest("this shell has a timeout of its own (BusyBox's): the wait without one is not reached")
        result = self.install(prefix)
        if not called.exists():
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.skipTest("this shell runs a built-in flock, which the test cannot stand in for")
        for result in [result, self.run_installer("--prefix", str(prefix), "--uninstall")]:
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("waiting for it to finish", result.stdout)
            self.assertIn("busy lock", result.stderr)
            self.assertEqual(program.read_bytes(), original)
        # Asked without waiting, then waited for, by each of the two runs.
        self.assertEqual(called.read_text().splitlines(), ["-n 9", "9", "-n 9", "9"])

    def second_run_while_the_first_copies(self, prefix, *second):
        """Update the installation in `prefix` and start `install.sh <second>` while that run copies the Wine setup.

        The first run is held in its `cp` for a moment, in which the second would be through if it did not
        wait. Returns the first run's result, the second's exit code and output, and whether the second
        finished while the first was held.
        """
        if not shutil.which("flock"):
            self.skipTest("needs flock (util-linux), which the installer takes its turn with")
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        tools = self.root / "tools"
        tools.mkdir()
        code, output, early = (self.root / name for name in ("second code", "second output", "second early"))
        nested = shlex.join([*SHELL, str(self.archive / "install.sh"), "--prefix", str(prefix), *second])
        # (9 is the first run's lock: a program it starts that stays would hold it, and this one stays)
        (tools / "cp").write_text(
            '#!/bin/sh\nif [ -z "${A2O_NESTED_INSTALL:-}" ]; then\n'
            f'    ( A2O_NESTED_INSTALL=1 {nested} >{shlex.quote(str(output))} 2>&1; echo $? >{shlex.quote(str(code))} )'
            ' >/dev/null 2>&1 9<&- &\n'
            f'    sleep 1\n    [ ! -e {shlex.quote(str(code))} ] || : >{shlex.quote(str(early))}\nfi\n'
            f'exec {shlex.quote(shutil.which("cp"))} "$@"\n')
        (tools / "cp").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        first = self.install(prefix)
        if not output.exists():
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            self.skipTest("this shell runs a built-in cp, which the test cannot stand in for")
        deadline = time.monotonic() + 20
        while not code.exists() or not code.read_text().strip():
            self.assertLess(time.monotonic(), deadline, "the second run did not end")
            time.sleep(0.02)
        return first, int(code.read_text()), output.read_text(), early.exists()

    def test_a_run_started_while_another_copies_waits_and_the_installation_is_whole(self):
        # 0.9.4, two installers started together over an installation, 100 pairs: in 37 one run stopped at
        # "File exists" or "Directory not empty", in 8 files of the Wine setup were gone at the end (setup.sh
        # among them) and in 18 a second copy of it lay inside the first, while a run said Done. Each run
        # removes the Wine setup and copies it again, and the other's copy went with it or into it.
        prefix = self.root / "prefix"
        first, code, output, early = self.second_run_while_the_first_copies(
            prefix, "--no-deps", "--no-udev", "--no-model", "--no-odyssey")
        self.assertFalse(early, "the second run did not wait for the first:\n" + output)
        self.assertEqual((first.returncode, code), (0, 0), first.stdout + first.stderr + output)
        self.assertIn("waiting for it to finish", output)
        setup = prefix / "share/any2odyssey/wine-lens"
        self.assertEqual(sorted(entry.name for entry in setup.iterdir()), ["setup.sh"])
        self.assertTrue(os.access(setup / "setup.sh", os.X_OK))
        self.assertTrue(os.access(prefix / "bin/any2odyssey", os.X_OK))
        self.assertEqual([entry.name for entry in (prefix / "bin").iterdir()], ["any2odyssey"])

    def test_a_removal_started_while_an_installation_copies_waits_and_removes_all_of_it(self):
        # Side by side (0.9.4), --uninstall took the program and the menu entry away and the installation
        # went on to copy the Wine setup and its own copy of this script: half an installation, of which
        # the installer said Done. Of 100 such pairs 20 ended that way.
        prefix = self.root / "prefix"
        first, code, output, early = self.second_run_while_the_first_copies(prefix, "--uninstall")
        self.assertFalse(early, "the removal did not wait for the installation:\n" + output)
        self.assertEqual((first.returncode, code), (0, 0), first.stdout + first.stderr + output)
        self.assert_removed(prefix)

    def test_ctrl_c_ends_a_run_that_waits_for_another(self):
        # The wait went through `timeout 300 flock`, and GNU's timeout puts itself into a process group of
        # its own, which a terminal's Ctrl+C does not reach. Under bash (sh on Arch, Fedora, openSUSE) the
        # run stayed, for up to five minutes, and then installed although Ctrl+C had been pressed; under
        # dash it ended only when the wait was over.
        if not shutil.which("flock"):
            self.skipTest("needs flock (util-linux), which the installer takes its turn with")
        prefix = self.root / "prefix"
        prefix.mkdir()
        other = os.open(prefix, os.O_RDONLY)  # another run, which holds the prefix for the whole test
        self.addCleanup(os.close, other)
        fcntl.flock(other, fcntl.LOCK_EX)
        command = [*SHELL, str(self.archive / "install.sh"), "--prefix", str(prefix), "--no-deps", "--no-udev",
                   "--no-model", "--no-odyssey"]
        pid, terminal = pty.fork()
        if pid == 0:
            try:
                os.chdir(self.root)
                os.execvpe(command[0], command, self.env)
            finally:
                os._exit(127)

        def read_for(seconds, until):
            """What the run prints within `seconds`, read until `until(text)` holds or the run has ended."""
            text, deadline = b"", time.monotonic() + seconds
            while time.monotonic() < deadline and not until(text):
                if select.select([terminal], [], [], 0.05)[0]:
                    try:
                        text += os.read(terminal, 4096)
                    except OSError:  # the run has ended and closed its side
                        break
            return text

        status = None
        try:
            said = read_for(20, lambda text: b"waiting for it to finish" in text)
            self.assertIn(b"waiting for it to finish", said)
            # Pressed again every second, as somebody does whose first Ctrl+C seemed to do nothing (one that
            # arrives before the wait itself has been started is not what is tested here).
            started, pressed = time.monotonic(), 0
            deadline = started + 10
            while time.monotonic() < deadline and status is None:
                if time.monotonic() >= started + 0.3 + pressed:
                    os.write(terminal, b"\x03")
                    pressed += 1
                read_for(0.05, lambda text: False)
                ended, code = os.waitpid(pid, os.WNOHANG)
                status = code if ended else None
            self.assertIsNotNone(status, "ten seconds after Ctrl+C the run still waits")
            self.assertNotEqual(os.waitstatus_to_exitcode(status), 0)
            self.assertEqual(list(prefix.iterdir()), [], "the run installed after Ctrl+C")
        finally:
            if status is None:
                # What a run that does not end has left: the session of the terminal, and the group that
                # timeout made for itself and its flock.
                for entry in Path("/proc").iterdir():
                    try:
                        session = int((entry / "stat").read_text().rsplit(")", 1)[1].split()[3])
                        if entry.name.isdigit() and session == pid:
                            os.kill(int(entry.name), signal.SIGKILL)
                    except (OSError, ValueError, IndexError):
                        pass
                os.waitpid(pid, 0)
            os.close(terminal)

    def lock_seen_by(self, name):
        """A stand-in that notes under `name` whether it could take the prefix's lock itself (0) or not (1).

        What the installer starts has the installer's open files. One that could not take the lock was
        started while the installer still held it, and for as long as such a program stays (the depth
        model's download, the Wine setup with its gigabyte to copy, Wine's server) the next installation
        or removal waits.
        """
        return (f'#!/bin/sh\nflock -n {shlex.quote(str(self.root / "prefix"))} true; '
                f'echo "{name} $?" >> {shlex.quote(str(self.root / "lock seen"))}\n')

    def test_the_lock_is_given_up_before_anything_is_started_that_stays(self):
        if not shutil.which("flock"):
            self.skipTest("needs flock (util-linux), which the installer takes its turn with")
        (self.archive / "any2odyssey").write_text(self.lock_seen_by("program"))
        (self.archive / "wine-lens/setup.sh").write_text(self.lock_seen_by("setup"))
        tools = self.root / "tools"
        tools.mkdir()
        for name in ("update-desktop-database", "gtk-update-icon-cache", "wineserver"):
            (tools / name).write_text(self.lock_seen_by(name))
            (tools / name).chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        login = pwd.getpwuid(os.getuid()).pw_name
        self.env.pop("USER", None)  # (the script then asks the system for the name, as this test does)
        self.windows_drive(f"run/media/{login}/Windows", self.block_device("a2ofix", "pci0000:00/ata1"))
        (self.system / "dev/odyssey-lens").touch()
        prefix = self.root / "prefix"
        # (an icon cache that is there: without one its tool is not run)
        (prefix / "share/icons/hicolor").mkdir(parents=True)
        (prefix / "share/icons/hicolor/icon-theme.cache").touch()
        result = self.run_installer("--prefix", str(prefix), "--no-deps", "--no-udev", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        seen = (self.root / "lock seen").read_text().splitlines()
        self.assertEqual(seen, ["update-desktop-database 0", "gtk-update-icon-cache 0", "program 0", "setup 0"],
                         result.stdout + result.stderr)
        # The removal: the caches' tools again, and Wine's server for the Wine side it is asked to remove.
        (self.root / "lock seen").unlink()
        (Path(self.env["ANY2ODYSSEY_DATA_DIR"]) / "wine-lens").mkdir(parents=True)
        result = self.run_installer("--prefix", str(prefix), "--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        seen = (self.root / "lock seen").read_text().splitlines()
        self.assertEqual(seen, ["update-desktop-database 0", "gtk-update-icon-cache 0", "wineserver 0"],
                         result.stdout + result.stderr)

    def a_setup_that_copies_its_scripts(self):
        """The archive's setup, as far as the installer's look at a Wine side goes: it puts its scripts
        into the data folder and notes what the Wine side was made from, with the lines the real
        setup.sh ends with (so that the installer is tried against the note as that script writes it)."""
        real = (LINUX.parents[1] / "contrib/wine-lens/setup.sh").read_text()
        noting = real[real.index("# What this Wine side was made from"):]
        self.assertIn("made-from", noting)
        (self.archive / "wine-lens/setup.sh").write_text(
            '#!/bin/sh\nset -eu\nprintf "%s\\000" "$@" > "$A2O_INSTALL_TEST_SETUP_LOG"\n'
            'HERE=$(cd "$(dirname "$0")" && pwd)\nT=$ANY2ODYSSEY_DATA_DIR/wine-lens\n'
            'mkdir -p "$T/tools"\ncp "$HERE"/tools/*.sh "$T/tools/"\n'
            'for script in any2odyssey-lens-helper any2odyssey-weaver; do\n'
            '    [ ! -f "$HERE/$script" ] || cp "$HERE/$script" "$T/"\ndone\n'
            + noting)

    def digest_of(self, folder, names):
        """The digest setup.sh and the installer make of files of the set-up (sha256sum's lines, sorted)."""
        lines = sorted(f"{hashlib.sha256((folder / name).read_bytes()).hexdigest()}  {name}\n" for name in names)
        return hashlib.sha256("".join(lines).encode()).hexdigest()

    def test_an_update_that_changes_only_what_the_setup_compiles_says_so(self):
        # The look at a Wine side compared the eight scripts setup.sh copies. A release that changed only a
        # stand-in's C source, tools/mkboard.py or setup.sh itself left the libraries of the version
        # before in the prefix, and neither the installer nor any2odyssey-setup said so.
        if not shutil.which("sha256sum"):
            self.skipTest("needs sha256sum (coreutils), which the Wine side's note is made with")
        data = Path(self.env["ANY2ODYSSEY_DATA_DIR"])
        files = {"tools/start-stack.sh": "#!/bin/sh\n", "tools/mkboard.py": "# the board\n",
                 "any2odyssey-lens-helper": "#!/bin/sh\n", "any2odyssey-weaver": "#!/bin/sh\n",
                 "src/cfgshim.c": "/* the stand-in */\n", "src/a2ocam.def": "EXPORTS\n"}
        for name, text in files.items():
            (self.archive / "wine-lens" / name).parent.mkdir(parents=True, exist_ok=True)
            (self.archive / "wine-lens" / name).write_text(text)
        self.a_setup_that_copies_its_scripts()
        prefix = self.root / "prefix"
        flags = ["--prefix", str(prefix), "--no-deps", "--no-udev", "--no-model"]

        def said(*extra):
            result = self.run_installer(*flags, *extra)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return [line for line in result.stdout.splitlines() if "another version" in line]

        (self.system / "dev/odyssey-lens").touch()
        self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"))
        self.assertEqual(said("--yes"), [])
        self.assertIsNotNone(self.setup_ran_with())
        # The note is what the real setup.sh's lines write: one digest, of the files as this test reads them.
        note = data / "wine-lens/made-from"
        self.assertEqual(note.read_text(), self.digest_of(self.archive / "wine-lens", ["setup.sh", *files]) + "\n")
        self.assertEqual(said("--no-odyssey"), [])
        # The next version changes one source that is compiled, and nothing that is copied.
        for name in ["src/cfgshim.c", "tools/mkboard.py", "setup.sh"]:
            with self.subTest(changed=name):
                changed = self.archive / "wine-lens" / name
                before = changed.read_text()
                changed.write_text(before + "# changed in the next version\n")
                lines = said("--no-odyssey")
                self.assertEqual(len(lines), 1, lines)
                self.assertIn(f"{data}/wine-lens was made by another version", lines[0])
                changed.write_text(before)
                self.assertEqual(said("--no-odyssey"), [])
        # Made again by the version that changed it: nothing to say.
        (self.archive / "wine-lens/src/cfgshim.c").write_text("/* the stand-in of the next version */\n")
        self.assertEqual(len(said("--no-odyssey")), 1)
        self.assertEqual(said("--yes"), [])
        self.assertEqual(said("--no-odyssey"), [])
        # A Wine side without the note, as 1.0.0 and earlier made it, with the same copied scripts: older
        # when what this version compiles from is not what 1.0.0 compiled from ...
        note.unlink()
        self.assertEqual(len(said("--no-odyssey")), 1)
        # ... and not for the lack of the note alone, where the sources are the ones 1.0.0 had.
        installer = self.archive / "install.sh"
        text = installer.read_text()
        ours = [line for line in text.splitlines() if line.startswith("BUILT_1_0_0=")]
        self.assertEqual(len(ours), 1)
        compiled = self.digest_of(self.archive / "wine-lens", ["src/cfgshim.c", "src/a2ocam.def", "tools/mkboard.py"])
        installer.write_text(text.replace(ours[0], f"BUILT_1_0_0={compiled}"))
        self.assertEqual(said("--no-odyssey"), [])
        # (its copied scripts still count, as before)
        (data / "wine-lens/tools/start-stack.sh").write_text("#!/bin/sh\n# of the version before\n")
        self.assertEqual(len(said("--no-odyssey")), 1)

    def test_an_update_says_when_the_wine_side_still_runs_another_versions_scripts(self):
        # Seen with the published archives and Arch packages of 0.9.7 and 0.9.8: after the update the data
        # folder's start-stack.sh was still 0.9.7's, in every run that did not make the Wine side again, and
        # no line of the installer's or of any2odyssey-setup's said so.
        data = Path(self.env["ANY2ODYSSEY_DATA_DIR"])
        scripts = ("tools/start-stack.sh", "tools/ensure-stack.sh", "tools/tracking.sh", "any2odyssey-lens-helper")
        for name in scripts:
            (self.archive / "wine-lens" / name).parent.mkdir(parents=True, exist_ok=True)
            (self.archive / "wine-lens" / name).write_text(f"#!/bin/sh\n# {name} of this version\n")
        self.a_setup_that_copies_its_scripts()
        prefix = self.root / "prefix"
        flags = ["--prefix", str(prefix), "--no-deps", "--no-udev", "--no-model"]

        def said(*extra):
            result = self.run_installer(*flags, *extra)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return [line for line in result.stdout.splitlines() if "another version" in line]

        # No Wine side at all: nothing to say.
        self.assertEqual(said("--no-odyssey"), [])
        # One that an earlier version made.
        for name in scripts:
            (data / "wine-lens" / name).parent.mkdir(parents=True, exist_ok=True)
            (data / "wine-lens" / name).write_text(f"#!/bin/sh\n# {name} of this version\n")
        (data / "wine-lens/tools/start-stack.sh").write_text("#!/bin/sh\n# start-stack.sh of the version before\n")
        lines = said("--no-odyssey")
        self.assertEqual(len(lines), 1, lines)
        self.assertIn(f"{data}/wine-lens was made by another version", lines[0])
        self.assertTrue(lines[0].endswith(f"{prefix}/share/any2odyssey/wine-lens/setup.sh /path/to/that/drive"), lines[0])
        # The monitor is there and no Windows drive is mounted: the Wine side is not made again.
        (self.system / "dev/odyssey-lens").touch()
        self.assertEqual(len(said("--yes")), 1)
        self.assertIsNone(self.setup_ran_with())
        # Nothing is said of what a run would do, nor after a run that made the Wine side again.
        self.assertEqual(said("--yes", "--dry-run"), [])
        drive = self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"))
        self.assertEqual(said("--yes"), [])
        self.assertEqual(self.setup_ran_with(), [str(drive)])
        self.assertEqual(said("--no-odyssey"), [])

    def test_the_packages_setup_says_that_an_installation_from_the_archive_is_still_in_the_way(self):
        # Seen with the published Arch package over a 0.9.1 installation in ~/.local: the old menu entry and
        # program went on being used, and any2odyssey-setup named the old program as the one to start.
        home, data = self.usual_place()
        flags = ["--no-deps", "--no-udev", "--no-model", "--no-odyssey"]
        result = self.run_installer("--packaged", *flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("is still in", result.stdout)
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        kept = self.wine_side(data)[:2]
        result = self.run_installer("--packaged", *flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = [line for line in result.stdout.splitlines() if "is still in" in line]
        self.assertEqual(len(lines), 1, result.stdout)
        self.assertIn(f"from the release archive is still in {home}/.local:", lines[0])
        self.assertIn("Wine side", lines[0])
        words = shlex.split(lines[0].split("): ", 1)[1])
        self.assertEqual(words, [str(self.archive / "install.sh"), "--uninstall", "--prefix", f"{home}/.local"])
        result = subprocess.run([*SHELL, *words], cwd=self.root, env=self.env, text=True,
                                capture_output=True, timeout=30, stdin=subprocess.DEVNULL)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for left in ["bin/any2odyssey", "share/applications/any2odyssey.desktop", "share/any2odyssey/install.sh"]:
            self.assertFalse((home / ".local" / left).exists(), f"{left} is still there")
        for file in kept:
            self.assertTrue(file.is_file(), f"removing the earlier installation removed {file}")
        result = self.run_installer("--packaged", *flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("is still in", result.stdout)

    def at_a_terminal(self, keys, *arguments):
        """Run the installer at a terminal of its own and type `keys` at its first question.

        Returns its exit code and what it printed (None for the code when it did not end).
        """
        command = [*SHELL, str(self.archive / "install.sh"), *arguments]
        pid, terminal = pty.fork()
        if pid == 0:
            try:
                os.chdir(self.root)
                os.execvpe(command[0], command, self.env)
            finally:
                os._exit(127)
        text, typed, status = b"", False, None
        deadline = time.monotonic() + 20
        try:
            while time.monotonic() < deadline:
                if select.select([terminal], [], [], 0.05)[0]:
                    try:
                        text += os.read(terminal, 4096)
                    except OSError:  # the run has ended and closed its side
                        break
                if not typed and text.endswith((b"[Y/n] ", b"[y/N] ")):
                    os.write(terminal, keys)
                    typed = True
        finally:
            ended, code = os.waitpid(pid, os.WNOHANG)
            if ended:
                status = os.waitstatus_to_exitcode(code)
            else:
                ended, code = None, None
                for _ in range(100):
                    ended, code = os.waitpid(pid, os.WNOHANG)
                    if ended:
                        break
                    time.sleep(0.05)
                if ended:
                    status = os.waitstatus_to_exitcode(code)
                else:
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
            os.close(terminal)
        return status, text.decode(errors="replace")

    def test_removing_an_archive_installation_keeps_the_wine_side_a_package_uses_too(self):
        # The package's set-up tells whoever still has an installation from the archive to remove it,
        # and says the settings and the depth model stay. That removal then asked "Remove the Wine side
        # (... about 1 GB)? [Y/n]", and the Wine side is in the data folder the package's program uses:
        # Enter, or --yes, removed the set-up of the Odyssey 3D that the move was meant to keep.
        home, data = self.usual_place()
        flags = ["--no-deps", "--no-udev", "--no-model", "--no-odyssey"]
        wine_side = data / "wine-lens"

        def installed_with_a_wine_side():
            result = self.run_installer(*flags)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return self.wine_side(data)

        # No package beside it: Enter and --yes remove the Wine side, as they did.
        installed_with_a_wine_side()
        code, said = self.at_a_terminal(b"\n", "--uninstall")
        self.assertEqual(code, 0, said)
        self.assertIn("[Y/n]", said)
        self.assertFalse(wine_side.exists(), said)
        # A distribution's package is installed as well.
        setup = self.system / "usr/bin/any2odyssey-setup"
        setup.parent.mkdir(parents=True)
        setup.write_text("#!/bin/sh\n")
        setup.chmod(0o755)
        kept = installed_with_a_wine_side()
        code, said = self.at_a_terminal(b"\n", "--uninstall")
        self.assertEqual(code, 0, said)
        self.assertIn("[y/N]", said)
        self.assertNotIn("[Y/n]", said)
        for file in kept:
            self.assertTrue(file.is_file(), f"Enter removed {file}\n{said}")
        self.assertIn("any2odyssey-setup --uninstall", said)
        self.assertFalse((home / ".local/bin/any2odyssey").exists())
        # --yes does not remove it either, and says how it is removed.
        installed_with_a_wine_side()
        result = self.run_installer("--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for file in kept:
            self.assertTrue(file.is_file(), f"--yes removed {file}\n{result.stdout}")
        self.assertIn("any2odyssey-setup --uninstall", result.stdout)
        self.assertFalse((home / ".local/bin/any2odyssey").exists())
        # Somebody who types y means it.
        installed_with_a_wine_side()
        code, said = self.at_a_terminal(b"y\n", "--uninstall")
        self.assertEqual(code, 0, said)
        self.assertFalse(wine_side.exists(), said)
        for file in kept[:2]:
            self.assertTrue(file.is_file(), f"{file} was removed")
        # The package's own removal (any2odyssey-setup --uninstall) is what removes it with --yes.
        self.wine_side(data)
        result = self.run_installer("--packaged", "--uninstall", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(wine_side.exists(), result.stdout)

    def test_the_archive_in_a_folder_named_like_an_installation_still_installs_to_the_usual_place(self):
        # Only the installed copy, which has no program beside it, takes the prefix from where it is.
        archive = self.root / "share" / "any2odyssey"
        archive.parent.mkdir()
        self.archive.rename(archive)
        self.archive = archive
        home = self.root / "home"
        home.mkdir()
        self.env["HOME"] = str(home)
        result = self.run_installer("--no-deps", "--no-udev", "--no-model", "--no-odyssey")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((home / ".local/bin/any2odyssey").is_file())
        self.assertFalse((self.root / "bin").exists())

    def test_help_lists_every_option(self):
        result = self.run_installer("--help")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(result.stdout.startswith("Install Any2Odyssey for Linux"), result.stdout)
        for option in ["--yes", "--no-deps", "--no-udev", "--no-model", "--no-odyssey", "--scaler ", "--no-scaler ",
                       "--windows-root DIR",
                       "--prefix DIR", "--packaged", "--dry-run", "--uninstall "]:
            self.assertIn(f"\n  {option}", result.stdout)
        self.assertNotIn("set -eu", result.stdout)

    def test_empty_or_multiline_prefix_is_rejected_before_installing(self):
        for prefix in ["", str(self.root / "bad\nline"), str(self.root / "bad\rline")]:
            with self.subTest(prefix=prefix):
                result = self.install(prefix, "--dry-run")
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn("prefix", result.stderr)

    def test_a_desktop_entry_that_is_a_link_is_replaced_and_not_written_through(self):
        # The program and the icon replaced a link; the entry was written into whatever the link named
        # (as root in a user's home: any file of the system).
        prefix = self.root / "prefix"
        other = self.root / "another file"
        other.write_text("not the installer's\n")
        entry = prefix / "share/applications/any2odyssey.desktop"
        entry.parent.mkdir(parents=True)
        entry.symlink_to(other)
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(other.read_text(), "not the installer's\n")
        self.assertFalse(entry.is_symlink())
        self.assertIn(f'Exec="{prefix}/bin/any2odyssey" %f\n', entry.read_text())
        self.assertEqual([path.name for path in entry.parent.glob("any2odyssey.desktop*")], ["any2odyssey.desktop"])

    def test_desktop_staging_does_not_follow_a_link_created_after_unlink(self):
        prefix = self.root / "prefix"
        other = self.root / "another file"
        other.write_text("not the installer's\n")
        staging = prefix / "share/applications/any2odyssey.desktop.new"
        tools = self.root / "tools"
        tools.mkdir()
        # Deterministically schedule a competing directory writer after unlink and before
        # the shell's redirection. The wrapper is test instrumentation, not the attack.
        real_rm = shlex.quote(shutil.which("rm"))
        (tools / "rm").write_text(
            f'#!/bin/sh\n{real_rm} "$@" || exit $?\n'
            f'if [ "$#" = 2 ] && [ "$2" = {shlex.quote(str(staging))} ]; then\n'
            f'    ln -s {shlex.quote(str(other))} "$2"\nfi\n'
        )
        (tools / "rm").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(other.read_text(), "not the installer's\n")
        entry = staging.with_suffix("")
        self.assertIn(f'Exec="{prefix}/bin/any2odyssey" %f\n', entry.read_text())

    def test_desktop_staging_rejects_a_substituted_link_and_cleans_up(self):
        prefix = self.root / "prefix"
        other = self.root / "another file"
        other.write_text("not the installer's\n")
        entry = prefix / "share/applications/any2odyssey.desktop"
        entry.parent.mkdir(parents=True)
        entry.write_text("previous desktop entry\n")
        tools = self.root / "tools"
        tools.mkdir()
        # Even if the staging directory's name is interfered with before redirection,
        # the exclusive open must reject an existing file or link.
        real_mktemp = shlex.quote(shutil.which("mktemp"))
        called = self.root / "mktemp was called"
        (tools / "mktemp").write_text(
            f'#!/bin/sh\nstage=$({real_mktemp} "$@") || exit $?\n'
            f': > {shlex.quote(str(called))}\n'
            f'ln -s {shlex.quote(str(other))} "$stage/entry" || exit $?\n'
            'printf "%s\\n" "$stage"\n'
        )
        (tools / "mktemp").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        result = self.install(prefix)
        if not called.exists():
            # BusyBox's shell can run its own mktemp without looking on the PATH (Arch's does): nothing
            # put the link there, and the installation simply succeeded.
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.skipTest("this shell runs a built-in mktemp, which the test cannot stand in for")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(other.read_text(), "not the installer's\n")
        self.assertEqual(entry.read_text(), "previous desktop entry\n")
        self.assertEqual(list(entry.parent.iterdir()), [entry])

    def test_overlapping_installs_do_not_remove_each_others_staging(self):
        prefix = self.root / "prefix"
        tools = self.root / "tools"
        tools.mkdir()
        called = self.root / "nested install completed"
        nested_log = self.root / "nested install.log"
        real_mktemp = shlex.quote(shutil.which("mktemp"))
        nested = shlex.join([*SHELL, str(self.archive / "install.sh"), "--prefix", str(prefix),
                             "--no-deps", "--no-udev", "--no-model", "--no-odyssey"])
        # Pause the first install just after it creates its staging directory. Run the
        # second to completion before letting the first open its staged entry.
        (tools / "mktemp").write_text(
            f'#!/bin/sh\nstage=$({real_mktemp} "$@") || exit $?\n'
            'if [ -z "${A2O_NESTED_INSTALL:-}" ]; then\n'
            f'    A2O_NESTED_INSTALL=1 {nested} > {shlex.quote(str(nested_log))} 2>&1 || exit $?\n'
            f'    : > {shlex.quote(str(called))}\nfi\n'
            'printf "%s\\n" "$stage"\n'
        )
        (tools / "mktemp").chmod(0o755)
        self.without_locks(tools)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        result = self.install(prefix)
        if not called.exists() and not nested_log.exists():
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.skipTest("this shell runs a built-in mktemp, which the test cannot stand in for")
        self.assertTrue(called.exists(), nested_log.read_text())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        entry = prefix / "share/applications/any2odyssey.desktop"
        self.assertIn(f'Exec="{prefix}/bin/any2odyssey" %f\n', entry.read_text())
        self.assertEqual(list(entry.parent.glob("any2odyssey.desktop*")), [entry])

    def test_other_staging_names_are_left_alone(self):
        prefix = self.root / "prefix"
        applications = prefix / "share/applications"
        left = applications / "any2odyssey.desktop.Ab3dE6gh1J"
        left.mkdir(parents=True)
        (left / "entry").write_text("half an entry")
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        (elsewhere / "kept").write_text("not the installer's\n")
        (applications / "any2odyssey.desktop.linkedAway").symlink_to(elsewhere)
        # Not a staging name (nine characters): left alone.
        (applications / "any2odyssey.desktop.ninechars").mkdir()
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(sorted(path.name for path in applications.glob("any2odyssey.desktop*")),
                         ["any2odyssey.desktop", "any2odyssey.desktop.Ab3dE6gh1J",
                          "any2odyssey.desktop.linkedAway", "any2odyssey.desktop.ninechars"])
        self.assertEqual((left / "entry").read_text(), "half an entry")
        self.assertTrue((applications / "any2odyssey.desktop.linkedAway").is_symlink())
        self.assertEqual((elsewhere / "kept").read_text(), "not the installer's\n")

    def test_a_staging_folder_abandoned_days_ago_is_removed_and_uninstalling_removes_them_all(self):
        # A run killed outright (SIGKILL, power) cannot remove its own, and no later run did: the folder
        # stayed in share/applications for good, after --uninstall too. One that is days old belongs to no
        # run that is still going; a fresh one may (the test above).
        prefix = self.root / "prefix"
        applications = prefix / "share/applications"
        elsewhere = self.root / "elsewhere"
        elsewhere.mkdir()
        (elsewhere / "entry").write_text("not the installer's\n")
        long_ago = time.time() - 3 * 24 * 3600
        abandoned = applications / "any2odyssey.desktop.Ab3dE6gh1J"
        fresh = applications / "any2odyssey.desktop.Zy3dE6gh1J"
        link = applications / "any2odyssey.desktop.linkedAway"
        for folder in (abandoned, fresh):
            folder.mkdir(parents=True)
            (folder / "entry").write_text("half an entry")
        link.symlink_to(elsewhere)
        os.utime(abandoned, (long_ago, long_ago))
        os.utime(elsewhere, (long_ago, long_ago))
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(sorted(path.name for path in applications.glob("any2odyssey.desktop*")),
                         ["any2odyssey.desktop", fresh.name, link.name])
        self.assertEqual((elsewhere / "entry").read_text(), "not the installer's\n")
        result = self.run_installer("--prefix", str(prefix), "--uninstall", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(fresh.is_dir())
        result = self.run_installer("--prefix", str(prefix), "--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual([path.name for path in applications.glob("any2odyssey.desktop*")], [link.name])
        self.assertEqual((elsewhere / "entry").read_text(), "not the installer's\n")

    def test_a_folder_of_the_users_named_like_a_staging_folder_keeps_its_files(self):
        # Ten characters after "any2odyssey.desktop." is all a staging folder's name says: a folder of the
        # user's own with such a name (a dated copy, say) was removed with everything in it, by an
        # installation once it was a day old and by --uninstall at any age.
        prefix = self.root / "prefix"
        applications = prefix / "share/applications"
        dated = applications / "any2odyssey.desktop.2026-11-14"
        dated.mkdir(parents=True)
        (dated / "notes.txt").write_text("the user's\n")
        long_ago = time.time() - 3 * 24 * 3600
        os.utime(dated, (long_ago, long_ago))
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((dated / "notes.txt").read_text(), "the user's\n")
        result = self.run_installer("--prefix", str(prefix), "--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((dated / "notes.txt").read_text(), "the user's\n")
        self.assertFalse((applications / "any2odyssey.desktop").exists())

    def test_a_wine_side_built_in_the_usual_place_survives_a_run_told_of_another_data_folder(self):
        # Installed and prepared with the data folder in its usual place, then installed again (an update)
        # from a shell whose XDG_DATA_HOME names another folder, as a sandboxed terminal's does: the
        # setup's files went to share/any2odyssey/wine-lens as a whole, in place of the Wine prefix with
        # the copy of Leia's runtime.
        home, data = self.usual_place()
        flags = ["--no-deps", "--no-udev", "--no-model", "--no-odyssey"]
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        kept = self.wine_side(data)
        for variable in ("XDG_DATA_HOME", "ANY2ODYSSEY_DATA_DIR"):
            with self.subTest(variable=variable):
                self.env[variable] = str(self.root / "another data folder")
                result = self.run_installer(*flags)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                for file in kept:
                    self.assertTrue(file.is_file(), f"installing again removed {file}")
                self.assertTrue((data / "wine-lens-setup/setup.sh").is_file())
                self.assertFalse((data / "wine-lens/setup.sh").exists())
                result = self.run_installer("--uninstall")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                for file in kept:
                    self.assertTrue(file.is_file(), f"--uninstall removed {file}")
                self.assertFalse((data / "wine-lens-setup").exists())
                del self.env[variable]

    def test_a_relative_xdg_data_home_counts_as_unset_as_the_program_reads_it(self):
        # XDG_DATA_HOME=~/.local/share set where nothing expands the ~ (or any other relative path) is
        # invalid by the XDG specification, and the program takes the usual folder instead. Taken as
        # written, the installer looked under the folder it was run from: it did not find the model the
        # program had installed and downloaded it again at every update, it had setup.sh build the Wine
        # side there, and it named that folder as the one the settings stay in.
        home, data = self.usual_place()
        model = data / "models/depth-anything-v2-small.onnx"
        model.parent.mkdir(parents=True)
        model.write_text("the model\n")
        before = sorted(path.name for path in self.root.iterdir())
        for value in ("relative/share", "~/.local/share", "./share"):
            with self.subTest(value=value):
                self.env["XDG_DATA_HOME"] = value
                result = self.run_installer("--no-deps", "--no-udev", "--no-odyssey", "--yes")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("already installed", result.stdout)
                self.assertFalse(self.log.exists(), "the program was asked to download the model again")
                result = self.run_installer("--uninstall")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"stay in {data};", result.stdout)
        self.assertEqual(sorted(path.name for path in self.root.iterdir()), before)
        # An absolute one is still the data folder's place.
        self.env["XDG_DATA_HOME"] = str(self.root / "xdg")
        result = self.run_installer("--uninstall")
        self.assertIn(f"stay in {self.root}/xdg/any2odyssey;", result.stdout)

    @unittest.skipUnless(os.geteuid() == 0, "needs root: the refusal is for a root installer")
    def test_root_does_not_install_into_a_folder_that_is_not_roots_alone(self):
        # A root installer in a folder another user can change writes where that user points it: the
        # staging above narrows that for the desktop entry and nothing closes it for the other files.
        def refused(prefix, named):
            result = self.install(prefix)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn(f"{named} is not root's alone", result.stderr)
            self.assertFalse((prefix / "bin").exists(), "something was installed all the same")
            self.assertFalse((prefix / "share/any2odyssey").exists())
            # A dry run says the same instead of listing steps it would refuse.
            self.assertEqual(self.install(prefix, "--dry-run").returncode, 1)

        # Another user's folder, here or further up (the usual case: root with a user's HOME).
        theirs = self.root / "theirs"
        theirs.mkdir()
        os.chown(theirs, 65534, 65534)
        refused(theirs, theirs)
        refused(theirs / "not/there/yet", theirs)
        inside = theirs / "roots"
        inside.mkdir()
        refused(inside, theirs)
        # Root's folder that anybody may write to, sticky or not, when things would be made right in it.
        for mode in (0o777, 0o1777):
            anybodys = self.root / f"anybodys {mode:o}"
            anybodys.mkdir()
            anybodys.chmod(mode)
            refused(anybodys, anybodys)
        # One folder inside root's prefix that is another user's.
        prefix = self.root / "prefix"
        applications = prefix / "share/applications"
        applications.mkdir(parents=True)
        os.chown(applications, 65534, 65534)
        refused(prefix, applications)
        # Root's folder below a sticky one (as every other test here is, under /tmp), and one the staff
        # group may write to (Debian's /usr/local), are root's to install into.
        sticky = self.root / "sticky"
        sticky.mkdir()
        sticky.chmod(0o1777)
        for name, mode in (("plain", 0o755), ("staff", 0o2775)):
            fine = sticky / name
            fine.mkdir()
            fine.chmod(mode)
            result = self.install(fine)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertTrue((fine / "bin/any2odyssey").is_file())
        # Uninstalling is not refused: a root run of an earlier version may have put the files there.
        os.chown(sticky / "plain", 65534, 65534)
        result = self.run_installer("--prefix", str(sticky / "plain"), "--uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_removed(sticky / "plain")

    @unittest.skipUnless(os.geteuid() == 0, "needs root: a Wine side that is another user's")
    def test_root_removal_leaves_a_wine_side_that_is_not_roots_own_and_runs_nothing_in_it(self):
        # Root with a user's HOME: stopping the Wine side runs a script from its folder and ends the
        # process a file there names, and all of it is the user's to write.
        prefix = self.root / "prefix"
        data = Path(self.env["ANY2ODYSSEY_DATA_DIR"])
        ran = self.root / "ran"
        log = self.root / "wineserver seen"
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "wineserver").write_text(f'#!/bin/sh\necho "wineserver $*" >> "{log}"\n')
        (tools / "wineserver").chmod(0o755)
        self.env["PATH"] = f"{tools}:{self.env['PATH']}"

        def a_wine_side(owner):
            result = self.install(prefix)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            wine = data / "wine-lens"
            (wine / "tools").mkdir(parents=True)
            (wine / "tools/tracking.sh").write_text(f'#!/bin/sh\necho "$1" >> "{ran}"\n')
            (wine / "tools/tracking.sh").chmod(0o755)
            (wine / "scaler.on").touch()
            for path in (wine, wine / "tools", wine / "tools/tracking.sh"):
                os.chown(path, owner, owner)
            return wine

        def removal():
            for path in (ran, log):
                path.unlink(missing_ok=True)
            result = self.run_installer("--prefix", str(prefix), "--uninstall", "--yes")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assert_removed(prefix)
            return result

        # Another user's: the program goes, the Wine side stays whole and nothing of it was run.
        wine = a_wine_side(65534)
        result = removal()
        self.assertIn(f"note: the Wine side stays in {wine}: it is not in folders that are root's alone",
                      result.stdout)
        self.assertTrue((wine / "tools/tracking.sh").is_file() and (wine / "scaler.on").is_file())
        self.assertFalse(ran.exists(), "root ran the other user's tracking.sh")
        self.assertFalse(log.exists(), "root ended the programs of the other user's Wine prefix")
        # So it is with root's own folder inside a data folder that is another user's ...
        shutil.rmtree(wine)
        wine = a_wine_side(0)
        os.chown(data, 65534, 65534)
        result = removal()
        self.assertIn("note: the Wine side stays in", result.stdout)
        self.assertTrue((wine / "tools/tracking.sh").is_file())
        self.assertFalse(ran.exists() or log.exists())
        # ... and with a data folder reached through a link in one: what the link names can change.
        os.chown(data, 0, 0)
        theirs = self.root / "theirs"
        theirs.mkdir()
        os.chown(theirs, 65534, 65534)
        (theirs / "data").symlink_to(data)
        self.env["ANY2ODYSSEY_DATA_DIR"] = str(theirs / "data")
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        os.chown(wine, 65534, 65534)
        result = removal()
        self.assertIn(f"note: the Wine side stays in {wine}:", result.stdout)
        self.assertFalse(ran.exists() or log.exists())
        # Root's own, through the same link, is stopped and removed as it always was.
        for path in (wine, wine / "tools", wine / "tools/tracking.sh"):
            os.chown(path, 0, 0)
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        result = removal()
        self.assertNotIn("the Wine side stays", result.stdout)
        self.assertFalse(wine.exists())
        self.assertEqual(ran.read_text(), "stop\n")
        self.assertIn("wineserver -k", log.read_text())

    @unittest.skipUnless(os.geteuid() == 0, "needs root: a data folder that is another user's")
    def test_root_installs_but_leaves_a_data_folder_that_is_not_roots_alone(self):
        # Root with a user's HOME (sudo -E): the model, the Wine side and the scaler's switch are made in
        # the data folder, which is the user's to change, and step 5 runs a whole set-up there. The
        # removal already left such a Wine side alone; the installation did all three steps as root.
        prefix = self.root / "prefix"
        data = Path(self.env["ANY2ODYSSEY_DATA_DIR"])
        drive = self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"))
        (self.system / "dev/odyssey-lens").touch()
        side, rule = self.scaler_fixture()

        def run(*extra):
            for path in (self.log, self.setup_log):
                path.unlink(missing_ok=True)
            result = self.run_installer("--prefix", str(prefix), "--no-deps", "--yes", "--scaler", *extra)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return result

        def left_out(result, named):
            self.assertEqual(result.stdout.count(f"skipped: this runs as root, and {named} is not root's alone"),
                             3, result.stdout)
            notes = [line for line in result.stdout.splitlines() if line.startswith("note: left out")]
            self.assertEqual(len(notes), 1, result.stdout)
            self.assertIn("the depth model, the Odyssey 3D's Wine side, the scaler's switch", notes[0])
            self.assertIn("without sudo", notes[0])
            self.assertIsNone(self.setup_ran_with(), "root ran the Wine set-up in the other user's folder")
            self.assertFalse(self.log.exists(), "root ran the program to fetch the model")
            self.assertFalse((side / "scaler.on").exists() or rule.exists(), result.stdout)
            return notes[0]

        # Another user's data folder: the program is installed, the three steps are left out and said.
        (side / "tools").mkdir(parents=True)
        (side / "any2odyssey-weaver").touch()
        for path in (data, side, side / "tools"):
            os.chown(path, 65534, 65534)
        note = left_out(run(), data)
        self.assertIn(shlex.quote(str(prefix / "share/any2odyssey/install.sh")), note)
        self.assertTrue((prefix / "bin/any2odyssey").is_file())
        # A dry run says the same, and not what it would run there.
        result = run("--dry-run")
        left_out(result, data)
        self.assertNotIn("--install-depth-model", result.stdout)
        # The distribution's package (any2odyssey-setup) names itself as what to run.
        (self.root / "bin").mkdir()
        shutil.copy(self.archive / "any2odyssey", self.root / "bin/any2odyssey")
        (self.root / "bin/any2odyssey").chmod(0o755)
        path = self.env["PATH"]
        self.env["PATH"] = f"{self.root / 'bin'}:{path}"
        result = self.run_installer("--packaged", "--no-deps", "--no-udev", "--yes", "--scaler")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Run any2odyssey-setup as the account", left_out(result, data))
        self.env["PATH"] = path
        # A data folder that does not exist yet, below a folder that is another user's.
        theirs = self.root / "theirs"
        theirs.mkdir()
        os.chown(theirs, 65534, 65534)
        self.env["ANY2ODYSSEY_DATA_DIR"] = str(theirs / "share/any2odyssey")
        side = theirs / "share/any2odyssey/wine-lens"
        left_out(run(), theirs)
        self.assertFalse((theirs / "share").exists())
        # Root's own data folder reached through a link in such a folder: what the link names can change.
        (theirs / "data").symlink_to(data)
        os.chown(data, 0, 0)
        self.env["ANY2ODYSSEY_DATA_DIR"] = str(theirs / "data")
        side = data / "wine-lens"
        for path in (side, side / "tools"):
            os.chown(path, 0, 0)
        result = run()
        self.assertNotIn("left out", result.stdout)
        # ... taken by its own path, which is root's alone, so root's own set-up is done as it always was.
        self.assertEqual(self.setup_ran_with(), [str(drive)])
        self.assertIn("--install-depth-model", self.log.read_text())
        self.assertTrue((side / "scaler.on").is_file() and rule.is_file(), result.stdout)

    def test_nothing_installed_can_be_written_by_others_whatever_the_umask(self):
        # With umask 000 the menu entry and the Wine setup, which are run as the user later, were
        # writable by everybody (the program itself, the icon and the documents never were).
        previous = os.umask(0)
        self.addCleanup(os.umask, previous)
        prefix = self.root / "prefix"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        writable = [str(path) for path in [prefix, *prefix.rglob("*")]
                    if not path.is_symlink() and path.stat().st_mode & 0o022]
        self.assertEqual(writable, [])
        self.assertTrue((prefix / "share/applications/any2odyssey.desktop").is_file())

    def only_package_manager(self, name, body):
        """Make `name` the one package manager on the PATH, whatever this machine has (pacman is asked first)."""
        tools = self.root / "tools"
        tools.mkdir()
        for folder in reversed(os.get_exec_path(self.env)):  # an earlier folder's program wins
            for tool in (Path(folder).iterdir() if Path(folder).is_dir() else []):
                if tool.name not in ("pacman", "apt-get", "dnf", "zypper"):
                    (tools / tool.name).unlink(missing_ok=True)
                    (tools / tool.name).symlink_to(tool)
        (tools / name).write_text(f"#!/bin/sh\n{body}\n")
        (tools / name).chmod(0o755)
        self.env["PATH"] = str(tools)

    def missing_packages(self, *arguments):
        result = self.run_installer("--prefix", str(self.root / "prefix"), "--no-udev", "--no-odyssey", *arguments)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = [line for line in result.stdout.splitlines() if line.startswith("   missing packages: ")]
        self.assertLessEqual(len(lines), 1, result.stdout)
        return lines[0].removeprefix("   missing packages: ").split() if lines else [], result.stdout

    def test_a_package_the_release_does_not_have_does_not_stop_the_others(self):
        # Ubuntu 24.04 has no ONNX Runtime package. With libonnxruntime-dev in its list apt-get installed
        # nothing ("E: Unable to locate package"): not PipeWire's library, without which the program does
        # not start, and not curl.
        called = self.root / "apt-argv"
        # (in the user's language, as the real apt-get writes: "E: Paket ... kann nicht gefunden werden."
        # is what apt 2.4 to 3.3 say in German)
        self.only_package_manager("apt-get", f'''echo "$*" >> "{called}"
[ "$1 $2" = "install -s" ] || exit 1
case ${{LC_ALL:-${{LC_MESSAGES:-${{LANG:-}}}}}} in de*) german=1 ;; *) german= ;; esac
for name in "$@"; do
    case $name in
        libonnxruntime-dev | zenity)
            failed=1
            if [ -n "$german" ]; then echo "E: Paket $name kann nicht gefunden werden."
            elif [ "$name" = zenity ]; then echo "E: Package '$name' has no installation candidate"
            else echo "E: Unable to locate package $name"; fi ;;
    esac
done
[ -z "$failed" ] || exit 100''')
        missing, output = self.missing_packages()
        self.assertIn("libpipewire-0.3-0", missing)
        self.assertNotIn("libonnxruntime-dev", missing)
        self.assertNotIn("zenity", missing)
        absent = [line for line in output.splitlines() if "not in this system's package lists" in line]
        self.assertEqual(len(absent), 1, output)
        self.assertIn("libonnxruntime-dev", absent[0].split())
        # The same on a system in another language: the installer asks in a way whose answer it can read.
        # Taken out, that was noticed by no test, and a German system was back at "nothing installed".
        english = dict(self.env)
        self.env.update(LANG="de_DE.UTF-8", LC_ALL="de_DE.UTF-8", LANGUAGE="de:en")
        try:
            german_missing, german_output = self.missing_packages()
        finally:
            self.env = english
        self.assertEqual(german_missing, missing, german_output)
        self.assertIn(absent[0], german_output.splitlines())
        # Asked for --no-deps the package manager is not run at all, and the names are listed as before.
        called.unlink()
        missing, output = self.missing_packages("--no-deps")
        self.assertIn("libonnxruntime-dev", missing)
        self.assertFalse(called.exists())

    def test_the_x11_keyboard_library_is_asked_for(self):
        # In an X11 session the program ended at once without libxkbcommon-x11 ("Library
        # libxkbcommon-x11.so could not be loaded"), which nothing the installer named brings.
        self.only_package_manager("apt-get", "exit 0")
        missing, _ = self.missing_packages()
        self.assertIn("libxkbcommon-x11-0", missing)
        library = self.system / "usr/lib/x86_64-linux-gnu/libxkbcommon-x11.so.0"
        library.parent.mkdir(parents=True)
        library.touch()
        missing, _ = self.missing_packages()
        self.assertNotIn("libxkbcommon-x11-0", missing)
        self.assertIn("libxkbcommon0", missing)

    def test_the_onnx_runtime_counts_only_under_the_name_the_program_opens(self):
        # The program opens libonnxruntime.so. Fedora's onnxruntime package has libonnxruntime.so.1 only
        # (the plain name is in onnxruntime-devel), as Debian's libonnxruntime1.21 has: with either
        # installed the runtime was taken for present, and on Fedora the package asked for was the wrong one.
        self.only_package_manager("dnf", "exit 0")
        for library in ["libonnxruntime.so.1", "libonnxruntime.so.1.26.0"]:
            (self.system / "usr/lib64" / library).parent.mkdir(parents=True, exist_ok=True)
            (self.system / "usr/lib64" / library).touch()
        missing, _ = self.missing_packages()
        self.assertIn("onnxruntime-devel", missing)
        self.assertNotIn("onnxruntime", missing)
        (self.system / "usr/lib64/libonnxruntime.so").symlink_to("libonnxruntime.so.1")
        missing, _ = self.missing_packages()
        self.assertNotIn("onnxruntime-devel", missing)

    def test_on_arch_the_cuda_runtime_is_not_asked_for_over_an_installed_runtime_without_it(self):
        # onnxruntime-cuda and onnxruntime-cpu both provide onnxruntime and conflict with it. On a machine
        # with an NVIDIA GPU and onnxruntime-cpu, 1.0.0 put onnxruntime-cuda into the one pacman
        # transaction: with --yes (--noconfirm) pacman answers its "Remove onnxruntime-cpu? [y/N]" with
        # no and installs nothing at all, so curl, zenity, Wine and the compilers stayed missing at
        # every run.
        self.only_package_manager("pacman", "exit 0")
        (self.root / "tools/nvidia-smi").unlink(missing_ok=True)
        (self.root / "tools/nvidia-smi").write_text("#!/bin/sh\nexit 0\n")
        (self.root / "tools/nvidia-smi").chmod(0o755)

        def swap_notes(output):
            return [line for line in output.splitlines() if line.startswith("note: ") and "onnxruntime-cuda" in line]

        # No runtime at all: the CUDA build and what it needs.
        missing, output = self.missing_packages()
        self.assertIn("onnxruntime-cuda", missing)
        self.assertIn("cudnn", missing)
        self.assertNotIn("onnxruntime-cpu", missing)
        self.assertEqual(swap_notes(output), [])
        # The runtime for the processor is installed: nothing that conflicts with it is asked for, and
        # a note says how to change over.
        (self.system / "usr/lib").mkdir(parents=True)
        (self.system / "usr/lib/libonnxruntime.so").touch()
        missing, output = self.missing_packages()
        self.assertNotIn("onnxruntime-cuda", missing)
        self.assertNotIn("cudnn", missing)
        self.assertIn("libpipewire", missing)
        notes = swap_notes(output)
        self.assertEqual(len(notes), 1, output)
        self.assertIn("runs on the processor", notes[0])
        self.assertIn("pacman -S onnxruntime-cuda cudnn", notes[0])
        # Not when the depth model is not wanted.
        missing, output = self.missing_packages("--no-model")
        self.assertNotIn("onnxruntime-cuda", missing)
        self.assertEqual(swap_notes(output), [])
        # The CUDA build is installed: what it still lacks is asked for, and there is nothing to note.
        (self.system / "usr/lib/libonnxruntime_providers_cuda.so").touch()
        missing, output = self.missing_packages()
        self.assertNotIn("onnxruntime-cuda", missing)
        self.assertIn("cudnn", missing)
        self.assertEqual(swap_notes(output), [])

    def test_an_installed_library_is_not_reported_missing_when_another_folder_has_none(self):
        # Without ldconfig (not on an ordinary user's PATH on Debian) the two usual folders were listed in
        # one ls, which fails when either pattern matches nothing: every library was reported missing.
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "pacman").write_text("#!/bin/sh\nexit 0\n")  # the Arch names, on any system
        (tools / "pacman").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        for library in ["usr/lib/x86_64-linux-gnu/libxkbcommon.so.0", "usr/lib64/libGL.so.1.7.0"]:
            (self.system / library).parent.mkdir(parents=True, exist_ok=True)
            (self.system / library).touch()
        result = self.install(self.root / "prefix")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = [line for line in result.stdout.splitlines() if line.startswith("   missing packages: ")]
        self.assertEqual(len(lines), 1, result.stdout)
        missing = lines[0].removeprefix("   missing packages: ").split()
        self.assertIn("libpipewire", missing)
        self.assertNotIn("libxkbcommon", missing)
        self.assertNotIn("libglvnd", missing)

    def test_the_packages_of_opensuse_are_known(self):
        # On openSUSE Tumbleweed the installer knew no package manager: it listed file names ("also
        # missing, under a name this script does not know"), installed nothing, and the program did not
        # start. The names are the ones zypper has there.
        self.only_package_manager("zypper", "exit 0")
        missing, output = self.missing_packages()
        for package in ["libpipewire-0_3-0", "libxkbcommon0", "libxkbcommon-x11-0", "libglvnd", "onnxruntime-devel"]:
            self.assertIn(package, missing)
        self.assertNotIn("this script does not know", output)

    def would_install_with(self, manager, version):
        """The package manager's command line as a dry run names it, with `manager` the one on the PATH.

        Run without the stand-in for /: with it the installer never comes to that command. Nothing is
        run or written by --dry-run, and what this machine has installed does not matter: curl is taken
        off the PATH, so that there is something to install.
        """
        self.only_package_manager(manager, f'[ "$1" != --version ] || echo "{version}"')
        (self.root / "tools/curl").unlink(missing_ok=True)
        if subprocess.run([*SHELL, "-c", "command -v curl"], env=self.env, capture_output=True).returncode == 0:
            self.skipTest("this shell has a curl of its own")
        del self.env["A2O_INSTALL_TEST_ROOT"]
        prefix = self.root / "prefix"
        result = self.run_installer("--prefix", str(prefix), "--dry-run", "--yes", "--no-udev", "--no-model",
                                    "--no-odyssey")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(prefix.exists())
        # "would run: [sudo ]<command> <packages>", or "As root, run:   <command> <packages>" without sudo.
        lines = [line for line in result.stdout.splitlines() if f"{manager} " in line and " curl" in line]
        self.assertEqual(len(lines), 1, result.stdout)
        return lines[0]

    def test_dnf_is_told_to_leave_out_a_name_its_lists_do_not_have(self):
        # AlmaLinux 10 and its relatives have no ONNX Runtime package, and with that one name unknown dnf
        # installed none of the others: no PipeWire library, and the program did not start. zypper does
        # the same. dnf 4 and dnf 5 call the option differently, and each refuses the other's.
        line = self.would_install_with("dnf", "4.20.0")
        self.assertIn("dnf install -y --skip-broken ", line)
        self.assertNotIn("--skip-unavailable", line)

    def test_dnf_5_is_told_in_its_own_words(self):
        line = self.would_install_with("dnf", "dnf5 version 5.2.17.0")
        self.assertIn("dnf install -y --skip-unavailable ", line)
        self.assertNotIn("--skip-broken", line)

    def test_zypper_is_told_to_leave_out_a_name_it_does_not_know(self):
        line = self.would_install_with("zypper", "zypper 1.14.94")
        self.assertIn("zypper --non-interactive --ignore-unknown install ", line)

    def test_with_yes_pacman_is_not_left_to_ask_a_question_of_its_own(self):
        # apt-get, dnf and zypper are told not to ask. pacman asked "Proceed with installation? [Y/n]"
        # after --yes too: run from a script (the published 0.9.6 archive, in a root tree of Arch, with
        # no terminal) it took the end of its input for a no and installed nothing.
        line = self.would_install_with("pacman", "Pacman v7.1.0 - libalpm v16.0.1")
        self.assertIn("pacman -S --needed --noconfirm ", line)

    def test_without_yes_pacman_keeps_its_own_question(self):
        # Without --yes the command the installer names (in its question, or for root to run where there
        # is no sudo) has no --noconfirm: pacman still shows what it is about to install and asks.
        self.only_package_manager("pacman", '[ "$1" != --version ] || echo "Pacman v7.1.0 - libalpm v16.0.1"')
        (self.root / "tools/curl").unlink(missing_ok=True)
        if subprocess.run([*SHELL, "-c", "command -v curl"], env=self.env, capture_output=True).returncode == 0:
            self.skipTest("this shell has a curl of its own")
        del self.env["A2O_INSTALL_TEST_ROOT"]
        prefix = self.root / "prefix"
        result = self.run_installer("--prefix", str(prefix), "--dry-run", "--no-udev", "--no-model", "--no-odyssey")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(prefix.exists())
        self.assertIn("pacman -S --needed ", result.stdout)
        self.assertNotIn("--noconfirm", result.stdout)

    def test_where_no_package_manager_is_known_the_missing_files_come_with_what_to_do(self):
        # Without one, the list began with "also" although nothing came before it, said nothing about
        # what to do with file names, and not that the program cannot start without two of them.
        self.only_package_manager("a2o-not-a-package-manager", "exit 0")
        result = self.run_installer("--prefix", str(self.root / "prefix"), "--no-udev", "--no-odyssey")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("   missing, under a name this script does not know for your distribution: libpipewire-0.3.so.0",
                      result.stdout)
        self.assertNotIn("also missing", result.stdout)
        self.assertIn("install the packages that have them with your package manager", result.stdout)
        self.assertIn("the program does not start", result.stdout)
        # Nor does the last line say Done over a program that cannot start.
        self.assertNotIn("Done.", result.stdout)
        self.assertIn("the program does not start without them: libpipewire-0.3.so.0 libxkbcommon.so.0",
                      result.stdout)
        for library in ["usr/lib64/libpipewire-0.3.so.0", "usr/lib/x86_64-linux-gnu/libxkbcommon.so.0.0.0"]:
            (self.system / library).parent.mkdir(parents=True, exist_ok=True)
            (self.system / library).touch()
        result = self.run_installer("--prefix", str(self.root / "prefix"), "--no-udev", "--no-odyssey")
        self.assertIn("\nDone. Start Any2Odyssey", result.stdout)
        self.assertNotIn("does not start without them", result.stdout)

    def test_a_program_that_may_not_be_run_where_it_was_put_is_not_called_done(self):
        # A home folder mounted noexec: the depth model's step said the program "is not there", and the
        # last line was Done. A stand-in mv takes the right to run from the program it puts in place,
        # which is all that a test for it sees of such a file system.
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "mv").write_text(
            f'#!/bin/sh\n{shlex.quote(shutil.which("mv"))} "$@" || exit $?\nfor last; do :; done\n'
            'case $last in */bin/any2odyssey) chmod a-x "$last" ;; esac\n')
        (tools / "mv").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{self.env['PATH']}"
        prefix = self.root / "prefix"
        result = self.run_installer("--prefix", str(prefix), "--no-deps", "--no-udev", "--no-odyssey", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        if os.access(prefix / "bin/any2odyssey", os.X_OK):
            self.skipTest("this shell runs a built-in mv, which the test cannot stand in for")
        self.assertIn("cannot be run where it is", result.stdout)
        self.assertIn(f"the system does not let a program run from {prefix}/bin", result.stdout)
        self.assertIn("--prefix DIR", result.stdout)
        self.assertNotIn("Done.", result.stdout)
        self.assertFalse(self.log.exists(), "the program was started all the same")

    def test_pgrep_is_asked_for_with_the_wine_side(self):
        # setup.sh stops without pgrep, and Fedora's and other minimal installations have none: the
        # installer installed Wine and the compilers there, and the set-up then ended at its tool check.
        (self.system / "dev/odyssey-lens").touch()
        self.only_package_manager("dnf", "exit 0")
        (self.root / "tools/pgrep").unlink(missing_ok=True)
        if subprocess.run([*SHELL, "-c", "command -v pgrep"], env=self.env, capture_output=True).returncode == 0:
            self.skipTest("this shell has a pgrep of its own (BusyBox's), which is there without the package")
        result = self.run_installer("--prefix", str(self.root / "prefix"), "--no-udev", "--no-model")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = [line for line in result.stdout.splitlines() if line.startswith("   missing packages: ")]
        self.assertEqual(len(lines), 1, result.stdout)
        self.assertIn("procps-ng", lines[0].split())

    def distribution_wine(self, candidate):
        """Say that apt's lists have wine in the version `candidate` (None: no such package there)."""
        policy = self.root / "tools/apt-cache"
        policy.unlink(missing_ok=True)
        answer = "" if candidate is None else (
            f"wine:\\n  Installed: (none)\\n  Candidate: {candidate}\\n  Version table:\\n     {candidate} 500\\n")
        # In the user's language, as the real apt-cache answers (seen with apt 2.4 to 3.3 on Debian 12
        # and 13 and Ubuntu 22.04 to 27.04); LANGUAGE has no say there once LC_ALL is C.
        german = (answer.replace("Installed: (none)", "Installiert:           (keine)")
                  .replace("Candidate:", "Installationskandidat:").replace("Version table:", "Versionstabelle:"))
        policy.write_text(f'#!/bin/sh\n[ "$1 $2" = "policy wine" ] || exit 1\n'
                          'case ${LC_ALL:-${LC_MESSAGES:-${LANG:-}}} in\n'
                          f'    de*) printf "{german}" ;;\n    *) printf "{answer}" ;;\nesac\n')
        policy.chmod(0o755)

    def test_a_distribution_wine_that_the_set_up_would_refuse_is_not_installed(self):
        # Debian 12 and 13 and Ubuntu up to 26.04 have Wine 8.0 to 10.0, and setup.sh refuses anything
        # below 11.6. 1.0.0 installed the distribution's wine all the same: the Odyssey 3D step then
        # ended at "this Wine is too old", and the package was in the way of WineHQ's.
        self.only_package_manager("apt-get", "exit 0")
        for name in ("wine", "x86_64-w64-mingw32-gcc"):
            (self.root / "tools" / name).unlink(missing_ok=True)
        (self.system / "dev/odyssey-lens").touch()
        self.windows_drive("mnt/windows", self.block_device("a2ofix", "pci0000:00/nvme0"))
        flags = ["--prefix", str(self.root / "prefix"), "--no-udev", "--no-model", "--yes"]

        def packages_and_output():
            self.setup_log.unlink(missing_ok=True)
            result = self.run_installer(*flags)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            lines = [line for line in result.stdout.splitlines() if line.startswith("   missing packages: ")]
            self.assertEqual(len(lines), 1, result.stdout)
            return lines[0].removeprefix("   missing packages: ").split(), result.stdout

        for candidate in ["10.0~repack-6", "8.0~repack-4", "9.0~repack-4build3", "1:10.0-1", "11.5~trixie-1", "11"]:
            with self.subTest(candidate=candidate):
                self.distribution_wine(candidate)
                missing, output = packages_and_output()
                self.assertNotIn("wine", missing)
                self.assertIn("gcc-mingw-w64-x86-64", missing)
                notes = [line for line in output.splitlines() if line.startswith("note: ") and "winehq-devel" in line]
                self.assertEqual(len(notes), 1, output)
                self.assertIn(f"({candidate}) is older than Wine 11.6", notes[0])
                self.assertIn("winehq-staging", notes[0])
                self.assertIn("   skipped: this part needs Wine 11.6 or newer", output)
                self.assertIsNone(self.setup_ran_with(), "the set-up was started without a Wine it takes")
        # On a system in another language apt-cache names the candidate in that language
        # ("Installationskandidat:"): the installer has to ask in a way whose answer it can read, or a
        # German system gets the old wine as before. No test asked this; real apt was asked in round 24.
        self.distribution_wine("10.0~repack-6")
        english = dict(self.env)
        self.env.update(LANG="de_DE.UTF-8", LC_ALL="de_DE.UTF-8", LANGUAGE="de:en")
        try:
            missing, output = packages_and_output()
        finally:
            self.env = english
        self.assertNotIn("wine", missing)
        self.assertIn("(10.0~repack-6) is older than Wine 11.6", output)
        # One that is new enough, one whose version cannot be read, none in the lists, no apt-cache:
        # asked for as before.
        for candidate in ["11.6~trixie-1", "11.20~trixie-1", "12.0~repack-1", "2:11.6-1", "(none)", "staging", None]:
            with self.subTest(candidate=candidate):
                self.distribution_wine(candidate)
                missing, output = packages_and_output()
                self.assertIn("wine", missing)
                self.assertNotIn("winehq", output)
                self.assertNotIn("this part needs Wine", output)
        (self.root / "tools/apt-cache").unlink()
        missing, output = packages_and_output()
        self.assertIn("wine", missing)
        # With --no-deps the packages are the user's business, and apt is asked nothing: the list is
        # what is missing, and the set-up says itself what it thinks of the Wine it finds.
        asked = self.root / "apt-cache-asked"
        self.distribution_wine("10.0~repack-6")
        policy = self.root / "tools/apt-cache"
        policy.write_text(policy.read_text().replace("#!/bin/sh\n", f'#!/bin/sh\necho asked > "{asked}"\n'))
        flags.append("--no-deps")
        missing, output = packages_and_output()
        self.assertIn("wine", missing)
        self.assertNotIn("winehq", output)
        self.assertFalse(asked.exists(), "apt was asked although --no-deps was given")
        self.assertIsNotNone(self.setup_ran_with())
        flags.remove("--no-deps")
        # A Wine that is installed is the set-up's to judge: nothing is said of the lists.
        self.distribution_wine("10.0~repack-6")
        (self.root / "tools/wine").write_text("#!/bin/sh\necho wine-11.20\n")
        (self.root / "tools/wine").chmod(0o755)
        result = self.run_installer(*flags)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("winehq", result.stdout)
        self.assertIsNotNone(self.setup_ran_with())

    def test_the_command_for_apt_leaves_out_a_wine_that_is_too_old(self):
        # As a dry run names the command, without the stand-in for / (with it no package is installed).
        self.only_package_manager("apt-get", "exit 0")
        for name in ("wine", "x86_64-w64-mingw32-gcc"):
            (self.root / "tools" / name).unlink(missing_ok=True)
        self.distribution_wine("10.0~repack-6")
        del self.env["A2O_INSTALL_TEST_ROOT"]
        prefix = self.root / "prefix"
        result = self.run_installer("--prefix", str(prefix), "--dry-run", "--yes", "--no-udev", "--no-model",
                                    "--windows-root", str(self.root / "no such drive"))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(prefix.exists())
        lines = [line for line in result.stdout.splitlines() if "apt-get install -y " in line]
        self.assertEqual(len(lines), 1, result.stdout)
        self.assertIn("gcc-mingw-w64-x86-64", lines[0].split())
        self.assertNotIn("wine", lines[0].split())
        self.assertIn("winehq-devel", result.stdout)
        self.assertIn("   skipped: this part needs Wine 11.6 or newer", result.stdout)

    def test_the_oldest_wine_is_the_one_the_set_up_names(self):
        # install.sh keeps the number beside a comment that names setup.sh, which decides it.
        ours = [line for line in (LINUX / "install.sh").read_text().splitlines() if line.startswith("WINE_MIN=")]
        self.assertEqual(len(ours), 1)
        oldest = ours[0].removeprefix("WINE_MIN=")
        setup = (LINUX.parents[1] / "contrib/wine-lens/setup.sh").read_text()
        self.assertIn(f"Wine {oldest} or newer is needed", setup)
        self.assertIn(f"Wine {oldest} or newer", (LINUX / "INSTALL.txt").read_text())

    def a_program_as_released(self):
        """The archive's program as an ELF file, as the released one is (the installer reads its first bytes)."""
        (self.archive / "any2odyssey").write_bytes(b"\x7fELF\x02\x01\x01" + bytes(57))
        (self.archive / "any2odyssey").chmod(0o755)

    def c_library(self, version):
        """Make getconf answer `version` when asked for the C library, as glibc's does ("glibc 2.41")."""
        tools = self.root / "libc-tools"
        tools.mkdir(exist_ok=True)
        (tools / "getconf").write_text(f'#!/bin/sh\n[ "$1" = GNU_LIBC_VERSION ] && [ -n "{version}" ] && echo "{version}"\n')
        (tools / "getconf").chmod(0o755)
        self.env["PATH"] = f"{tools}{os.pathsep}{os.environ['PATH']}"

    def test_a_system_without_glibc_is_refused_before_anything_is_installed(self):
        # On Alpine (musl) everything was installed, the depth model's step said "any2odyssey: not found",
        # and the last line was "Done. Start Any2Odyssey from the application menu".
        self.a_program_as_released()
        self.c_library("")
        prefix = self.root / "prefix"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("GNU C library", result.stderr)
        self.assertIn("musl", result.stderr)
        self.assertFalse(prefix.exists())
        # The same system with glibc's loader: installed.
        (self.system / "lib64").mkdir()
        (self.system / "lib64/ld-linux-x86-64.so.2").touch()
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((prefix / "bin/any2odyssey").is_file())

    def test_a_loader_of_glibcs_name_in_front_of_musl_is_not_taken_for_glibc(self):
        # Alpine with its gcompat package has /lib64/ld-linux-x86-64.so.2, and 0.9.5 installed there: the
        # program ends at "Error relocating ...: mallopt: symbol not found", and with PipeWire's library
        # and libxkbcommon installed the installer's last line was Done.
        self.a_program_as_released()
        self.c_library("")
        for folder in ("lib64", "lib"):
            (self.system / folder).mkdir()
        (self.system / "lib64/ld-linux-x86-64.so.2").touch()
        (self.system / "lib/ld-musl-x86_64.so.1").touch()
        prefix = self.root / "prefix"
        result = self.install(prefix)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("the C library here is musl", result.stderr)
        self.assertIn("gcompat", result.stderr)
        self.assertFalse(prefix.exists())
        # A system with glibc that has musl beside it (Arch's musl package, for building with it) is
        # not refused: its getconf names glibc.
        self.c_library("glibc 2.42")
        result = self.install(prefix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((prefix / "bin/any2odyssey").is_file())

    def test_a_c_library_older_than_the_program_needs_is_refused(self):
        # On AlmaLinux 9 (glibc 2.34) the program does not start ("libm.so.6: version `GLIBC_2.35' not
        # found"); the installer installed it all the same and ended with Done.
        self.a_program_as_released()
        (self.system / "lib64").mkdir()
        (self.system / "lib64/ld-linux-x86-64.so.2").touch()
        for number, (version, accepted) in enumerate([("glibc 2.34", False), ("glibc 2.9", False), ("glibc 2.35", True),
                                                      ("glibc 2.41", True), ("glibc 2.41.9000", True),
                                                      ("", True), ("not a version", True)]):
            with self.subTest(version=version):
                self.c_library(version)
                prefix = self.root / f"prefix-{number}"
                result = self.install(prefix)
                self.assertEqual(result.returncode, 0 if accepted else 1, result.stdout + result.stderr)
                self.assertEqual(prefix.exists(), accepted)
                if not accepted:
                    self.assertIn(f"its C library is {version}", result.stderr)
                    self.assertIn("glibc 2.35 or newer", result.stderr)


DEPTH_SETUP = LINUX.parents[1] / "contrib/depth-runtime/setup.sh"
DEPTH_LIBRARIES = ["libcudart.so.13", "libcublas.so.13", "libcurand.so.10", "libcudnn.so.9"]
DEPTH_RUNTIME = {
    "libonnxruntime.so.1", "libonnxruntime.so.1.32.0", "libonnxruntime_providers_shared.so",
    "libonnxruntime_providers_tensorrt.so", "libnvinfer.so.10", "libnvonnxparser.so.10",
    "libnvinfer_plugin.so.10", "libnvinfer_builder_resource_sm120.so.10.16.1",
}


def depth_wheels(folder, flavour="good"):
    """Stand-ins for the two wheels in `folder`, with the names inside that the real ones have."""
    members = {
        "onnxruntime_gpu-1.32.0-cp312-cp312-manylinux_2_28_x86_64.whl": [
            "onnxruntime/__init__.py", "onnxruntime/capi/libonnxruntime.so.1.32.0",
            "onnxruntime/capi/libonnxruntime_providers_shared.so",
            "onnxruntime/capi/libonnxruntime_providers_tensorrt.so",
            "onnxruntime/capi/onnxruntime_pybind11_state.cpython-312-x86_64-linux-gnu.so",
        ],
        "tensorrt_cu13_libs-10.16.1.11-py3-none-manylinux_2_28_x86_64.whl": [
            "tensorrt_libs/__init__.py", "tensorrt_libs/libnvinfer.so.10", "tensorrt_libs/libnvonnxparser.so.10",
            "tensorrt_libs/libnvinfer_plugin.so.10",
            "tensorrt_libs/libnvinfer_builder_resource_sm120.so.10.16.1",
            "tensorrt_libs/libnvinfer_builder_resource_win_sm120.so.10.16.1",
        ],
    }
    for wheel, names in members.items():
        with zipfile.ZipFile(folder / wheel, "w") as archive:
            for name in names:
                archive.writestr(zipfile.ZipInfo(name, (2026, 1, 1, 0, 0, 0)), f"{flavour} {name}\n")
    return sorted(members)


@unittest.skipUnless(os.uname().machine == "x86_64" and shutil.which("cc"), "x86_64 runtime and cc required")
class DepthRuntimeTests(unittest.TestCase):
    """contrib/depth-runtime/setup.sh with stand-ins: nothing is downloaded and no real library is opened.

    The script under test is a copy with the SHA-256 of two small stand-in wheels in place of the real
    ones' (its only difference). The CUDA libraries are empty ones, `python3 -m venv` makes a folder whose
    pip notes that it was reached (and copies the wheels from a folder when the test names one), and `df`
    answers with plenty of room unless a test says otherwise.
    """

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="any2odyssey-depth-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.data = self.root / "data"
        self.wheels = self.root / "wheels"
        self.notes = self.root / "notes"
        self.source = self.root / "index"
        self.libraries = self.root / "libraries"
        tools = self.root / "tools"
        for folder in [self.data, self.wheels, self.notes, self.source, self.libraries, tools, self.root / "home"]:
            folder.mkdir()
        self.stub = self.libraries / "stub.so"
        subprocess.run(["cc", "-x", "c", "-shared", "-fPIC", "-", "-o", str(self.stub)],
                       input="void fixture(void) {}\n", text=True, check=True)
        for name in DEPTH_LIBRARIES:
            (self.libraries / name).symlink_to(self.stub)
        self.names = depth_wheels(self.wheels)
        depth_wheels(self.source)
        text = DEPTH_SETUP.read_text()
        for real, name in [("09637f3e38a1addc308dec5ef825a36eeb786e9615f45ec76aa29909df5cdd36", self.names[0]),
                           ("91142c8ab3c58bed213cf1a563a6eb4e4f0ac529d05b5f909073acece0e3b712", self.names[1])]:
            self.assertEqual(text.count(real), 2, "the script names each SHA-256 for pip and for the unpacking")
            text = text.replace(real, hashlib.sha256((self.wheels / name).read_bytes()).hexdigest())
        self.script = self.root / "setup.sh"
        self.script.write_text(text)
        python = shlex.quote(shutil.which("python3"))
        (tools / "python3").write_text(f"""#!/bin/sh
if [ "$1" = -m ] && [ "$2" = venv ]; then
    mkdir -p "$3/bin"
    cat > "$3/bin/pip" <<'PIP'
#!/bin/sh
echo reached-pip >&2
[ ! -d "${{TMPDIR%/tmp}}/new" ] || echo partial-unpack-retained >&2
printf '%s\\n' "$@" > "$A2O_DEPTH_TEST_NOTES/pip-args"
printf '%s\\n' "${{TMPDIR:-}}" > "$A2O_DEPTH_TEST_NOTES/pip-tmpdir"
cat "${{TMPDIR%/tmp}}/pid" > "$A2O_DEPTH_TEST_NOTES/run-pid"
[ -n "${{A2O_DEPTH_TEST_SOURCE:-}}" ] || exit 1
while [ $# -gt 0 ]; do [ "$1" != -d ] || target=$2; shift; done
cp "$A2O_DEPTH_TEST_SOURCE"/*.whl "$target"/
PIP
    chmod 755 "$3/bin/pip"
    exit 0
fi
# The step that puts the runtime in place (python3 - NEW LIVE OLD) finds something in its way.
if [ "$#" = 4 ] && [ "$1" = - ] && [ -e "$A2O_DEPTH_TEST_NOTES/block-publish" ]; then
    rm -rf "$3"
    : > "$3"
fi
exec {python} "$@"
""")
        self.free = tools / "free-kilobytes"
        self.free.write_text("100000000\n")
        (tools / "df").write_text(
            '#!/bin/sh\n: > "$A2O_DEPTH_TEST_NOTES/df-asked"\n'
            'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"\n'
            f'echo "stand-in 200000000 1 $(cat {shlex.quote(str(self.free))}) 1% /"\n')
        for tool in ["python3", "df"]:
            (tools / tool).chmod(0o755)
        self.env = {key: value for key, value in os.environ.items()
                    if key not in ("XDG_DATA_HOME", "LD_PRELOAD", "PYTHONPATH", "TMPDIR")}
        self.env.update(PATH=f"{tools}:{os.environ['PATH']}", HOME=str(self.root / "home"),
                        ANY2ODYSSEY_DATA_DIR=str(self.data), LD_LIBRARY_PATH=str(self.libraries),
                        A2O_DEPTH_TEST_NOTES=str(self.notes))

    def run_setup(self, *arguments, **changes):
        return subprocess.run([*SHELL, str(self.script), *arguments], cwd=self.root, env=dict(self.env, **changes),
                              text=True, capture_output=True, timeout=60, stdin=subprocess.DEVNULL)

    def staging(self, data=None):
        return sorted(path.name for path in (data or self.data).glob(".depth-runtime.*"))

    def assert_runtime(self, flavour="good", data=None):
        runtime = (data or self.data) / "depth-runtime"
        self.assertEqual({path.name for path in runtime.iterdir()}, DEPTH_RUNTIME)
        self.assertEqual(os.readlink(runtime / "libonnxruntime.so.1"), "libonnxruntime.so.1.32.0")
        self.assertEqual((runtime / "libnvinfer.so.10").read_text(), f"{flavour} tensorrt_libs/libnvinfer.so.10\n")
        self.assertEqual((runtime / "libnvinfer.so.10").stat().st_mode & 0o777, 0o755)

    def test_wheels_whole_in_the_folder_named_need_no_pip_and_no_network(self):
        result = self.run_setup(str(self.wheels))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("reached-pip", result.stderr)
        self.assert_runtime()
        self.assertEqual(self.staging(), [])
        self.assertEqual(sorted(path.name for path in self.wheels.iterdir()), self.names)

    def test_a_wheel_that_is_missing_or_another_file_is_fetched_and_not_unpacked_as_it_is(self):
        for case in ["missing", "changed"]:
            with self.subTest(case=case):
                folder = self.root / case
                folder.mkdir()
                depth_wheels(folder)
                if case == "missing":
                    (folder / self.names[1]).unlink()
                else:
                    with open(folder / self.names[1], "r+b") as wheel:
                        wheel.seek(40)
                        wheel.write(b"X")
                # pip is reached and cannot help: nothing is installed, nothing is left.
                result = self.run_setup(str(folder))
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("reached-pip", result.stderr)
                self.assertIn("the download failed", result.stderr)
                self.assertFalse((self.data / "depth-runtime").exists())
                self.assertEqual(self.staging(), [])
                self.assertNotIn("partial-unpack-retained", result.stderr)
                self.assertIn("--no-cache-dir", (self.notes / "pip-args").read_text().splitlines())
                # pip brings the right file: that one is unpacked.
                result = self.run_setup(str(folder), A2O_DEPTH_TEST_SOURCE=str(self.source))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assert_runtime()
                shutil.rmtree(self.data / "depth-runtime")

    def test_a_download_goes_through_a_folder_of_its_own_and_not_through_tmp(self):
        result = self.run_setup(A2O_DEPTH_TEST_SOURCE=str(self.source))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("reached-pip", result.stderr)
        self.assert_runtime()
        self.assertEqual(self.staging(), [])
        # pip keeps a wheel of 3.7 GB in TMPDIR while it downloads it; /tmp is memory on most desktops.
        kept = (self.notes / "pip-tmpdir").read_text().strip()
        self.assertTrue(kept.startswith(f"{self.data}/.depth-runtime."), kept)
        # Each run notes its process in its folder, for a later run to tell a folder that was left behind.
        self.assertTrue((self.notes / "run-pid").read_text().strip().isdigit())

    def test_an_upgrade_takes_the_old_runtimes_place_and_clears_the_engines(self):
        (self.data / "depth-runtime").mkdir()
        (self.data / "depth-runtime/old-marker").write_text("old\n")
        (self.data / "depth-engines/1274x714").mkdir(parents=True)
        # In one step, where the file system can exchange two folders (ext4, btrfs, xfs, tmpfs, overlayfs):
        # the installed runtime is never moved away first. Whoever tries (rename, renameat, mv) is refused
        # here by a library put in front of the C library's; the exchange itself is let through.
        shim = self.root / "runtime-stays.so"
        subprocess.run(["cc", "-x", "c", "-shared", "-fPIC", "-", "-o", str(shim), "-ldl"], text=True, check=True, input="""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <string.h>
static int live(const char *path) {
    size_t length = strlen(path);
    return length >= 14 && strcmp(path + length - 14, "/depth-runtime") == 0;
}
int rename(const char *from, const char *to) {
    if (live(from)) { errno = EPERM; return -1; }
    return ((int (*)(const char *, const char *))dlsym(RTLD_NEXT, "rename"))(from, to);
}
int renameat(int a, const char *from, int b, const char *to) {
    if (live(from)) { errno = EPERM; return -1; }
    return ((int (*)(int, const char *, int, const char *))dlsym(RTLD_NEXT, "renameat"))(a, from, b, to);
}
int renameat2(int a, const char *from, int b, const char *to, unsigned int flags) {
    if (live(from) && !(flags & 2)) { errno = EPERM; return -1; }
    return ((int (*)(int, const char *, int, const char *, unsigned int))dlsym(RTLD_NEXT, "renameat2"))(a, from, b, to, flags);
}
""")
        result = self.run_setup(str(self.wheels), LD_PRELOAD=str(shim))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("cannot exchange", result.stdout + result.stderr)
        self.assert_runtime()
        self.assertFalse((self.data / "depth-engines").exists())
        self.assertEqual(self.staging(), [])

    def test_a_file_system_that_cannot_exchange_two_folders_still_gets_the_new_runtime(self):
        # NFS and other file systems answer EINVAL, a kernel before 3.15 ENOSYS: a library put in front
        # of the C library's renameat2 answers in their place.
        for answer in ["EINVAL", "ENOSYS"]:
            with self.subTest(answer=answer):
                shim = self.root / f"no-exchange-{answer}.so"
                subprocess.run(["cc", "-x", "c", "-shared", "-fPIC", "-", "-o", str(shim)], text=True, check=True,
                               input="#include <errno.h>\nint renameat2(int a, const char *b, int c, const char *d, "
                                     f"unsigned int e) {{ (void)a; (void)b; (void)c; (void)d; (void)e; errno = {answer}; "
                                     "return -1; }\n")
                shutil.rmtree(self.data / "depth-runtime", ignore_errors=True)
                (self.data / "depth-runtime").mkdir()
                (self.data / "depth-runtime/old-marker").write_text("old\n")
                result = self.run_setup(str(self.wheels), LD_PRELOAD=str(shim))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("cannot exchange", result.stdout)
                self.assert_runtime()
                self.assertEqual(self.staging(), [])

    def test_the_engines_are_kept_when_the_new_runtime_could_not_be_put_in_place(self):
        (self.data / "depth-runtime").mkdir()
        (self.data / "depth-runtime/old-marker").write_text("old\n")
        (self.data / "depth-engines/1274x714").mkdir(parents=True)
        (self.notes / "block-publish").touch()
        result = self.run_setup(str(self.wheels))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("is a link or a file", result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertTrue((self.data / "depth-engines/1274x714").is_dir())
        self.assertEqual(self.staging(), [])

    def test_a_runtime_folder_that_is_a_link_is_refused_before_anything_is_fetched(self):
        (self.root / "elsewhere").mkdir()
        (self.data / "depth-runtime").symlink_to(self.root / "elsewhere")
        result = self.run_setup()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("is a link or a file", result.stderr)
        self.assertNotIn("reached-pip", result.stderr)
        self.assertEqual(self.staging(), [])

    def test_what_is_unpacked_is_the_bytes_that_were_checked(self):
        # The larger wheel is a pipe: whoever opens it first reads the right file, and whoever opens it
        # again reads another one with the same names inside (a folder that changes under the script).
        other = self.root / "other"
        other.mkdir()
        depth_wheels(other, "changed")
        good, changed = (self.wheels / self.names[1]).read_bytes(), (other / self.names[1]).read_bytes()
        pipe = self.wheels / self.names[1]
        pipe.unlink()
        os.mkfifo(pipe)
        done = threading.Event()

        def serve():
            for content in [good, changed, changed, changed]:
                try:
                    with open(pipe, "wb") as writer:
                        if done.is_set():
                            return
                        writer.write(content)
                except BrokenPipeError:
                    pass
                # Until that reader has closed: the next one is to begin a file of its own.
                while not done.is_set():
                    try:
                        os.close(os.open(pipe, os.O_WRONLY | os.O_NONBLOCK))
                    except OSError:
                        break
                    time.sleep(0.005)

        thread = threading.Thread(target=serve, daemon=True)
        thread.start()
        try:
            result = self.run_setup(str(self.wheels))
        finally:
            done.set()
            # Let the writer go that waits for a reader.
            for _ in range(200):
                if not thread.is_alive():
                    break
                os.close(os.open(pipe, os.O_RDONLY | os.O_NONBLOCK))
                thread.join(timeout=0.05)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("reached-pip", result.stderr)
        self.assert_runtime("good")

    def test_a_relative_xdg_data_home_counts_as_unset_as_the_program_reads_it(self):
        home_data = self.root / "home/.local/share/any2odyssey"
        home_data.mkdir(parents=True)
        (self.root / "relative/any2odyssey").mkdir(parents=True)
        env = dict(self.env, XDG_DATA_HOME="relative")
        del env["ANY2ODYSSEY_DATA_DIR"]
        result = subprocess.run([*SHELL, str(self.script), str(self.wheels)], cwd=self.root, env=env, text=True,
                                capture_output=True, timeout=60, stdin=subprocess.DEVNULL)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_runtime(data=home_data)
        self.assertEqual(list((self.root / "relative/any2odyssey").iterdir()), [])

    def test_too_little_room_is_said_before_anything_is_fetched(self):
        self.run_setup(str(self.wheels))
        if not (self.notes / "df-asked").exists():
            self.skipTest("this shell runs a df of its own before the one on the PATH (BusyBox)")
        shutil.rmtree(self.data / "depth-runtime")
        for arguments, free, needed in [((), 7 * 1048576, "8 GB"), ((str(self.wheels),), 6 * 1048576, "7 GB")]:
            with self.subTest(needed=needed):
                self.free.write_text(f"{free}\n")
                result = self.run_setup(*arguments)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn(f"needs {needed}", result.stderr)
                self.assertNotIn("reached-pip", result.stderr)
                self.assertEqual(list(self.data.iterdir()), [])
        # An answer of df that is no number is no reason to stop.
        self.free.write_text("-\n")
        result = self.run_setup(str(self.wheels))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_what_a_run_that_was_ended_outright_left_is_removed_and_a_running_ones_is_not(self):
        ended = subprocess.Popen(["true"])
        ended.wait()
        for name, process in [(".depth-runtime.ended", ended.pid), (".depth-runtime.running", os.getpid())]:
            (self.data / name / "wheels").mkdir(parents=True)
            (self.data / name / "pid").write_text(f"{process}\n")
        # The script of 1.0.5 and 1.0.6 noted no process: its folder goes when it is days old.
        for name, days in [(".depth-runtime.unmarked", 0), (".depth-runtime.unmarked-old", 3)]:
            (self.data / name).mkdir()
            then = time.time() - days * 86400
            os.utime(self.data / name, (then, then))
        result = self.run_setup(str(self.wheels))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.staging(), [".depth-runtime.running", ".depth-runtime.unmarked"])

    def test_a_reader_that_goes_away_leaves_no_staging_folder(self):
        # `setup.sh | head -n 1`: the script is ended by SIGPIPE at its next line, and dash runs no EXIT
        # trap for a signal that is not caught.
        process = subprocess.Popen([*SHELL, str(self.script), str(self.wheels)], cwd=self.root, env=self.env,
                                   stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL)
        process.stdout.close()
        process.wait(timeout=60)
        self.assertEqual(self.staging(), [])

    def test_the_library_the_cuda_provider_needs_is_asked_for_too(self):
        (self.libraries / "libcurand.so.10").unlink()
        result = self.run_setup(str(self.wheels))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("could not load libcurand.so.10", result.stderr)
        self.assertEqual(list(self.data.iterdir()), [])

    def test_a_cuda_library_that_is_cut_short_is_named_as_damaged(self):
        (self.libraries / "libcudnn.so.9").unlink()
        (self.libraries / "libcudnn.so.9").write_bytes(self.stub.read_bytes()[:4096])
        result = self.run_setup(str(self.wheels))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        # The loader ends python3 with SIGBUS over such a file, or refuses it where it notices in time.
        self.assertTrue("is damaged" in result.stderr or "could not load libcudnn.so.9" in result.stderr, result.stderr)
        self.assertEqual(list(self.data.iterdir()), [])

    def test_a_python_without_ctypes_is_told_and_not_shown_as_a_traceback(self):
        # A Python built without libffi (pyenv where its headers are missing), Debian's python3-minimal.
        (self.root / "modules/ctypes").mkdir(parents=True)
        (self.root / "modules/ctypes/__init__.py").write_text("raise ModuleNotFoundError(\"No module named '_ctypes'\")\n")
        result = self.run_setup(str(self.wheels), PYTHONPATH=str(self.root / "modules"))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("cannot open libraries", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_a_python_older_than_3_8_is_told_before_anything_is_fetched(self):
        # Stand-in for an old python3 (Ubuntu 18.04 and openSUSE Leap 15 have 3.6): this one says it is 3.6.
        (self.root / "modules").mkdir()
        (self.root / "modules/sitecustomize.py").write_text("import sys\nsys.version_info = (3, 6, 15, 'final', 0)\n")
        result = self.run_setup(PYTHONPATH=str(self.root / "modules"))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("python3 is 3.6 here", result.stderr)
        self.assertNotIn("reached-pip", result.stderr)
        self.assertEqual(list(self.data.iterdir()), [])

    @unittest.skipUnless(os.geteuid() == 0, "needs root: the refusal is for a script run with sudo")
    def test_as_root_another_users_data_folder_is_refused(self):
        os.chown(self.data, 65534, 65534)
        result = self.run_setup(str(self.wheels))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("run it as yourself", result.stderr)
        self.assertEqual(list(self.data.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
