#!/usr/bin/env python3
"""Unit tests for radv-rdna2.sh and radv-build.sh (isolated temp fixtures)."""
import hashlib
import os
import pty
import select
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def make_fake_elf(path: Path, version_str: str, elf_class: int = 2, extra: bytes = b"") -> str:
    """Create a minimal ELF header + embedded Mesa version string; return sha256."""
    header = b"\x7fELF" + bytes([elf_class]) + b"\x01\x01" + b"\x00" * 9
    data = header + b"\x00" * 16 + version_str.encode("ascii") + b"\x00" + extra
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return hashlib.sha256(data).hexdigest()


def make_icd_json(path: Path, lib_path: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        '{\n'
        '    "ICD": {\n'
        '        "api_version": "1.4.305",\n'
        f'        "library_path": "{lib_path}"\n'
        '    },\n'
        '    "file_format_version": "1.0.0"\n'
        '}\n'
    )


def make_fake_sysfs(sysfs: Path, devices: list[tuple[str, str, str, str, str, bool]]) -> None:
    """Create fake /sys/bus/pci/devices entries.
    devices: [(slot, vendor, device, pci_class, driver_name, has_board_info)]
    """
    sysfs.mkdir(parents=True, exist_ok=True)
    drivers_root = sysfs.parent / "drivers"
    for slot, vendor, dev_id, pci_class, drv, board_info in devices:
        d = sysfs / slot
        d.mkdir(parents=True, exist_ok=True)
        (d / "vendor").write_text(vendor + "\n")
        (d / "device").write_text(dev_id + "\n")
        (d / "class").write_text(pci_class + "\n")
        if drv:
            drv_dir = drivers_root / drv
            drv_dir.mkdir(parents=True, exist_ok=True)
            (d / "driver").symlink_to(drv_dir)
        if board_info:
            (d / "board_info").write_text("discrete\n")


def make_fake_builder(
    path: Path,
    mode_to_version: dict[str, str],
    fail: bool = False,
    count_file: Path | None = None,
    write_state: bool = False,
) -> None:
    """Create a fake radv-build.sh script that emits a valid managed RADV dir."""
    lines = [
        "#!/usr/bin/env bash",
        "set -euo pipefail",
        'MODE="$1"; shift',
        'OUT=""',
        'VER=""',
        'while [ $# -gt 0 ]; do',
        '  case "$1" in',
        '    --out) OUT="$2"; shift 2 ;;',
        '    --version) VER="$2"; shift 2 ;;',
        '    --instructions) echo "ROLLBACK_INSTRUCTIONS_SHOWN" >&2; exit 0 ;;',
        '    --yes) shift ;;',
        '    *) shift ;;',
        '  esac',
        'done',
    ]
    if count_file is not None:
        lines.append(f'echo "$MODE" >> "{count_file}"')
    if fail:
        lines.append('echo "simulated builder failure" >&2; exit 3')
    else:
        lines += [
            'if [ "$MODE" = rollback ]; then',
            f'  VSTR="{mode_to_version.get("rollback", "Mesa 26.2.6")}"',
            '  SUB="mesa-26.2.6"',
            'else',
            f'  VSTR="{mode_to_version.get("patch", "Mesa 26.3.1-larp-pfpsync1")}"',
            '  SUB="mesa-26.3.1-larp-pfpsync1"',
            'fi',
            'mkdir -p "$OUT/$SUB"',
            'LIB="$OUT/$SUB/libvulkan_radeon.so"',
            'ICD="$OUT/$SUB/radeon_icd.json"',
            'printf "\\x7fELF\\x02\\x01\\x01\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00%s\\x00" "$VSTR" > "$LIB"',
            'cat > "$ICD" <<EOF',
            '{"ICD":{"api_version":"1.4.305","library_path":"$LIB"},"file_format_version":"1.0.0"}',
            'EOF',
            'SHA="$(sha256sum "$LIB" | awk \'{print $1}\')"',
        ]
        if write_state:
            lines += [
                'cat > "$OUT/state" <<EOF',
                'managed_icd=$ICD',
                'managed_lib=$LIB',
                'managed_mode=$MODE',
                'managed_sha256=$SHA',
                'managed_version=$VSTR',
                'EOF',
            ]
        lines += [
            'printf "RADV_BUILT_ICD=%s\\nRADV_BUILT_LIB=%s\\nRADV_BUILT_SHA256=%s\\nRADV_BUILT_VERSION=%s\\n" "$ICD" "$LIB" "$SHA" "$VSTR"',
        ]
    path.write_text("\n".join(lines) + "\n")
    path.chmod(0o755)


class TestRadvRdna2(unittest.TestCase):
    def setUp(self):
        (ROOT / "cache/build-work").mkdir(parents=True, exist_ok=True)

    def run_bash(self, script: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
        base_env = {
            "PATH": os.environ["PATH"],
            "HOME": os.environ["HOME"],
            "LANG": "C.UTF-8",
            "LARP_TEST_NO_ETC_VULKAN": "1",
            "LARP_TEST_SKIP_LDD": "1",
        }
        if env:
            base_env.update(env)
        preamble = (
            'HERE="$1"; '
            'is_rdna2_device() { case "$1" in 0x73a?|0x73bf|0x73c?|0x73d?|0x73e?|0x73ff|0x742[0-4]|0x743f) return 0 ;; esac; return 1; }; '
            'source "$HERE/radv-rdna2.sh"; '
        )
        return subprocess.run(
            ["bash", "-euo", "pipefail", "-c", preamble + script, "test", str(ROOT)],
            env=base_env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
        )

    def test_icd_resolution_precedence_bare_soname_and_elf64_filter(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-icd-") as tmp:
            t = Path(tmp)
            # XDG dir has 32-bit RADV (must be skipped) + 64-bit bare soname RADV.
            lib32 = t / "lib32/libvulkan_radeon.so"
            make_fake_elf(lib32, "Mesa 26.3.1", elf_class=1)
            make_icd_json(t / "xdg/vulkan/icd.d/radeon_icd.i686.json", str(lib32))

            lib64 = t / "lib64/libvulkan_radeon.so"
            make_fake_elf(lib64, "Mesa 26.3.1-arch3.5", elf_class=2)
            make_icd_json(t / "xdg/vulkan/icd.d/radeon_icd.x86_64.json", "libvulkan_radeon.so")

            # Custom ICD via VK_DRIVER_FILES overrides XDG.
            custom_lib = t / "custom/libvulkan_radeon.so"
            make_fake_elf(custom_lib, "Mesa 26.2.6", elf_class=2)
            custom_icd = t / "custom/radeon_icd.json"
            make_icd_json(custom_icd, "./libvulkan_radeon.so")

            # XDG default picks 64-bit libvulkan_radeon.so and skips 32-bit.
            r = self.run_bash(
                'larp_find_active_radv; larp_radv_inspect "$RADV_LIB_PATH"; '
                'printf "%s|%s|%s\\n" "$RADV_LIB_PATH" "$RADV_MESA_VERSION_STR" "$RADV_PFP_STATUS"',
                {
                    "XDG_CONFIG_HOME": str(t / "empty"),
                    "XDG_CONFIG_DIRS": str(t / "empty"),
                    "XDG_DATA_HOME": str(t / "empty"),
                    "XDG_DATA_DIRS": str(t / "xdg"),
                    "LARP_TEST_LIB_DIRS": str(t / "lib64"),
                },
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), f"{lib64.resolve()}|Mesa 26.3.1-arch3.5|unpatched")

            # VK_DRIVER_FILES wins over XDG and resolves relative ./libvulkan_radeon.so.
            r = self.run_bash(
                'larp_find_active_radv; larp_radv_inspect "$RADV_LIB_PATH"; '
                'printf "%s|%s|%s\\n" "$RADV_LIB_PATH" "$RADV_MESA_VERSION_STR" "$RADV_PFP_STATUS"',
                {
                    "VK_DRIVER_FILES": str(custom_icd),
                    "XDG_DATA_DIRS": str(t / "xdg"),
                    "LARP_TEST_LIB_DIRS": str(t / "lib64"),
                },
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), f"{custom_lib.resolve()}|Mesa 26.2.6|patched")

            # Multiple distinct 64-bit RADV libraries => ambiguous => returns non-zero.
            r = self.run_bash(
                'if larp_find_active_radv; then echo FOUND; else echo AMBIGUOUS; fi',
                {
                    "VK_DRIVER_FILES": f"{custom_icd}:{t / 'xdg/vulkan/icd.d/radeon_icd.x86_64.json'}",
                    "LARP_TEST_LIB_DIRS": str(t / "lib64"),
                },
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), "AMBIGUOUS")

            # VK_ADD_DRIVER_FILES is ignored by Vulkan Loader when VK_DRIVER_FILES is set.
            r = self.run_bash(
                'larp_find_active_radv; larp_radv_inspect "$RADV_LIB_PATH"; echo "$RADV_MESA_VERSION_STR"',
                {
                    "VK_DRIVER_FILES": str(custom_icd),
                    "VK_ADD_DRIVER_FILES": str(t / "xdg/vulkan/icd.d/radeon_icd.x86_64.json"),
                    "LARP_TEST_LIB_DIRS": str(t / "lib64"),
                },
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), "Mesa 26.2.6")

            # Set-but-empty VK_DRIVER_FILES="" overrides default search (no driver found).
            r = self.run_bash(
                'if larp_find_active_radv; then echo FOUND; else echo NONE; fi',
                {
                    "VK_DRIVER_FILES": "",
                    "XDG_DATA_DIRS": str(t / "xdg"),
                    "LARP_TEST_LIB_DIRS": str(t / "lib64"),
                },
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), "NONE")

            # LD_LIBRARY_PATH takes precedence over ldconfig / fallback dirs and skips 32-bit .so.
            ld_override = t / "ld64/libvulkan_radeon.so"
            make_fake_elf(ld_override, "Mesa 26.2.5", elf_class=2)
            r = self.run_bash(
                'larp_find_active_radv; larp_radv_inspect "$RADV_LIB_PATH"; '
                'printf "%s|%s\\n" "$RADV_LIB_PATH" "$RADV_MESA_VERSION_STR"',
                {
                    "XDG_CONFIG_HOME": str(t / "empty"),
                    "XDG_CONFIG_DIRS": str(t / "empty"),
                    "XDG_DATA_HOME": str(t / "empty"),
                    "XDG_DATA_DIRS": str(t / "xdg"),
                    "LD_LIBRARY_PATH": f"{t / 'lib32'}:{t / 'ld64'}",
                    "LARP_TEST_LIB_DIRS": str(t / "lib64"),
                },
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), f"{ld_override.resolve()}|Mesa 26.2.5")

    def test_version_classification_and_fixed_in_cutoff(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-ver-") as tmp:
            t = Path(tmp)
            cases = [
                ("Mesa 25.3.4", "", "patched"),
                ("Mesa 26.2.6", "", "patched"),
                ("Mesa 26.3.0", "", "unpatched"),
                ("Mesa 26.3.1-arch3.5", "", "unpatched"),
                ("Mesa 27.0.0-devel", "", "unpatched"),
                ("Mesa 26.3.1-larp-pfpsync1", "", "patched"),
                ("Mesa 26.3.2", "26.3.3", "unpatched"),
                ("Mesa 26.3.3-rc1", "26.3.3", "patched"),
                ("Mesa 26.3.3", "26.3.3", "patched"),
                ("Mesa 26.4.0", "26.3.3", "patched"),
            ]
            for idx, (vstr, fixed_in, expected) in enumerate(cases):
                with self.subTest(vstr=vstr, fixed_in=fixed_in):
                    lib = t / f"lib_{idx}.so"
                    make_fake_elf(lib, vstr)
                    r = self.run_bash(
                        f'RADV_PFP_FIXED_IN="{fixed_in}"; larp_radv_inspect "{lib}"; echo "$RADV_PFP_STATUS"'
                    )
                    self.assertEqual(r.returncode, 0, r.stderr)
                    self.assertEqual(r.stdout.strip(), expected)

    def test_strict_rdna2_gpu_detection(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-gpu-") as tmp:
            t = Path(tmp)
            # Single amdgpu-bound RX 6800 + Ryzen iGPU (no board_info): unambiguous RDNA2.
            s1 = t / "s1/devices"
            make_fake_sysfs(s1, [
                ("0000:03:00.0", "0x1002", "0x73bf", "0x030000", "amdgpu", True),
                ("0000:0c:00.0", "0x1002", "0x13c0", "0x030000", "amdgpu", False),
            ])
            r = self.run_bash('larp_rdna2_active_gpu "" && echo YES || echo NO', {"LARP_TEST_SYSFS": str(s1)})
            self.assertEqual(r.stdout.strip(), "YES")

            # Bound to vfio-pci: must NOT match.
            s2 = t / "s2/devices"
            make_fake_sysfs(s2, [("0000:03:00.0", "0x1002", "0x73bf", "0x030000", "vfio-pci", True)])
            r = self.run_bash('larp_rdna2_active_gpu "" && echo YES || echo NO', {"LARP_TEST_SYSFS": str(s2)})
            self.assertEqual(r.stdout.strip(), "NO")

            # Two discrete AMD GPUs (RDNA2 + RDNA4) without selector: ambiguous -> NO; with 1002:73bf! -> YES.
            s3 = t / "s3/devices"
            make_fake_sysfs(s3, [
                ("0000:03:00.0", "0x1002", "0x73bf", "0x030000", "amdgpu", True),
                ("0000:04:00.0", "0x1002", "0x7550", "0x030000", "amdgpu", True),
            ])
            r = self.run_bash('larp_rdna2_active_gpu "" && echo YES || echo NO', {"LARP_TEST_SYSFS": str(s3)})
            self.assertEqual(r.stdout.strip(), "NO")
            r = self.run_bash('larp_rdna2_active_gpu "1002:73bf!" && echo YES || echo NO', {"LARP_TEST_SYSFS": str(s3)})
            self.assertEqual(r.stdout.strip(), "YES")

            # Non-zero DRI_PRIME makes GPU selection ambiguous -> NO.
            r = self.run_bash(
                'larp_rdna2_active_gpu "" && echo YES || echo NO',
                {"LARP_TEST_SYSFS": str(s1), "DRI_PRIME": "1"},
            )
            self.assertEqual(r.stdout.strip(), "NO")

            # Steam Deck APU (0x163f, no board_info, no other dGPU) -> YES.
            s4 = t / "s4/devices"
            make_fake_sysfs(s4, [("0000:04:00.0", "0x1002", "0x163f", "0x030000", "amdgpu", False)])
            r = self.run_bash('larp_rdna2_active_gpu "" && echo YES || echo NO', {"LARP_TEST_SYSFS": str(s4)})
            self.assertEqual(r.stdout.strip(), "YES")

            # Ryzen Raphael RDNA2 iGPU (0x164e) beside an RDNA4 dGPU (0x7550) -> NO.
            s5 = t / "s5/devices"
            make_fake_sysfs(s5, [
                ("0000:0c:00.0", "0x1002", "0x164e", "0x030000", "amdgpu", False),
                ("0000:03:00.0", "0x1002", "0x7550", "0x030000", "amdgpu", True),
            ])
            r = self.run_bash('larp_rdna2_active_gpu "" && echo YES || echo NO', {"LARP_TEST_SYSFS": str(s5)})
            self.assertEqual(r.stdout.strip(), "NO")

    def test_auto_barrier_pfp_sync_non_tty_note_once_and_sha_retrigger(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-nontty-") as tmp:
            t = Path(tmp)
            sysfs = t / "sysfs/devices"
            make_fake_sysfs(sysfs, [("0000:03:00.0", "0x1002", "0x73bf", "0x030000", "amdgpu", True)])
            lib = t / "lib/libvulkan_radeon.so"
            make_fake_elf(lib, "Mesa 26.3.1-arch3.5")
            make_icd_json(t / "xdg/vulkan/icd.d/radeon_icd.json", str(lib))
            state_dir = t / "state"
            env = {
                "LARP_TEST_SYSFS": str(sysfs),
                "LARP_RADV_STATE_DIR": str(state_dir),
                "XDG_CONFIG_HOME": str(t / "empty"),
                "XDG_CONFIG_DIRS": str(t / "empty"),
                "XDG_DATA_HOME": str(t / "empty"),
                "XDG_DATA_DIRS": str(t / "xdg"),
            }
            check_cmd = (
                'NVIDIA_ON=0; SAFE_MODE=0; PROBE_MODE=0; MESA_SELECT=""; USER_BARRIER_PFP_SYNC=""; LOG=/dev/null; '
                'larp_rdna2_mesa_check; '
                'printf "PFP=%s AUTO=%s MANAGED=%s\\n" "${LARP_BARRIER_PFP_SYNC-unset}" "$RDNA2_BARRIER_PFP_AUTO" "$MANAGED_RADV_ICD"'
            )
            # First non-TTY launch: auto-enables BARRIER_PFP_SYNC=1 and prints one-time note.
            r1 = self.run_bash(check_cmd, env)
            self.assertEqual(r1.returncode, 0, r1.stderr)
            self.assertEqual(r1.stdout.strip(), "PFP=1 AUTO=1 MANAGED=")
            self.assertIn("auto-enabling BARRIER_PFP_SYNC=1", r1.stderr)

            # Second non-TTY launch with identical .so: still auto-enables, does NOT repeat the note.
            r2 = self.run_bash(check_cmd, env)
            self.assertEqual(r2.returncode, 0, r2.stderr)
            self.assertEqual(r2.stdout.strip(), "PFP=1 AUTO=1 MANAGED=")
            self.assertNotIn("auto-enabling BARRIER_PFP_SYNC=1", r2.stderr)

            # Distro updates libvulkan_radeon.so to a new unpatched build -> new SHA-256 -> note fires once again.
            make_fake_elf(lib, "Mesa 26.3.2-arch1.0")
            r3 = self.run_bash(check_cmd, env)
            self.assertEqual(r3.returncode, 0, r3.stderr)
            self.assertIn("auto-enabling BARRIER_PFP_SYNC=1", r3.stderr)

            # Switching back to the original 26.3.1 binary must NOT re-emit the note (multi-hash set)
            # and must NOT duplicate lines in deps/radv/state.
            make_fake_elf(lib, "Mesa 26.3.1-arch3.5")
            r3b = self.run_bash(check_cmd, env)
            self.assertEqual(r3b.returncode, 0, r3b.stderr)
            self.assertNotIn("auto-enabling BARRIER_PFP_SYNC=1", r3b.stderr)
            state_lines = (state_dir / "state").read_text().splitlines()
            self.assertEqual(len(state_lines), len(set(state_lines)), state_lines)

            # Explicit BARRIER_PFP_SYNC=0 disables auto-enable and skips note/prompt.
            r4 = self.run_bash(
                'NVIDIA_ON=0; SAFE_MODE=0; PROBE_MODE=0; MESA_SELECT=""; USER_BARRIER_PFP_SYNC=0; LARP_BARRIER_PFP_SYNC=0; LOG=/dev/null; '
                'larp_rdna2_mesa_check; printf "PFP=%s AUTO=%s\\n" "$LARP_BARRIER_PFP_SYNC" "$RDNA2_BARRIER_PFP_AUTO"',
                env,
            )
            self.assertEqual(r4.returncode, 0, r4.stderr)
            self.assertEqual(r4.stdout.strip(), "PFP=0 AUTO=0")

            # Invalid BARRIER_PFP_SYNC=true warns and still auto-enables BARRIER_PFP_SYNC=1.
            r4b = self.run_bash(
                'NVIDIA_ON=0; SAFE_MODE=0; PROBE_MODE=0; MESA_SELECT=""; USER_BARRIER_PFP_SYNC=true; LOG=/dev/null; '
                'larp_rdna2_mesa_check; printf "PFP=%s AUTO=%s\\n" "${LARP_BARRIER_PFP_SYNC-unset}" "$RDNA2_BARRIER_PFP_AUTO"',
                env,
            )
            self.assertEqual(r4b.returncode, 0, r4b.stderr)
            self.assertIn("ignoring invalid BARRIER_PFP_SYNC='true'", r4b.stderr)
            self.assertEqual(r4b.stdout.strip(), "PFP=1 AUTO=1")

            # Safe mode ignores managed ICDs/saved state and skips prompts, but STILL auto-enables
            # BARRIER_PFP_SYNC=1 on unpatched Mesa 26.3+ (the safe launcher default).
            r5 = self.run_bash(
                'NVIDIA_ON=0; SAFE_MODE=1; PROBE_MODE=0; MESA_SELECT=""; USER_BARRIER_PFP_SYNC=""; LOG=/dev/null; '
                'larp_rdna2_mesa_check; printf "PFP=%s AUTO=%s MANAGED=%s\\n" "${LARP_BARRIER_PFP_SYNC-unset}" "$RDNA2_BARRIER_PFP_AUTO" "$MANAGED_RADV_ICD"',
                env,
            )
            self.assertEqual(r5.returncode, 0, r5.stderr)
            self.assertEqual(r5.stdout.strip(), "PFP=1 AUTO=1 MANAGED=")

    def test_interactive_prompt_choices_managed_icd_and_ack(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-tty-") as tmp:
            t = Path(tmp)
            sysfs = t / "sysfs/devices"
            make_fake_sysfs(sysfs, [("0000:03:00.0", "0x1002", "0x73bf", "0x030000", "amdgpu", True)])
            lib = t / "lib/libvulkan_radeon.so"
            make_fake_elf(lib, "Mesa 26.3.1-arch3.5")
            make_icd_json(t / "xdg/vulkan/icd.d/radeon_icd.json", str(lib))
            builder = t / "fake-radv-build.sh"
            make_fake_builder(builder, {})

            def run_with_pty(state_dir: Path, send_input: bytes, extra_env: dict[str, str] | None = None) -> tuple[int, str]:
                master_fd, slave_fd = pty.openpty()
                env = {
                    "PATH": os.environ["PATH"],
                    "HOME": os.environ["HOME"],
                    "LANG": "C.UTF-8",
                    "LARP_TEST_NO_ETC_VULKAN": "1",
                    "LARP_TEST_SKIP_LDD": "1",
                    "LARP_TEST_SYSFS": str(sysfs),
                    "LARP_RADV_STATE_DIR": str(state_dir),
                    "LARP_RADV_BUILDER": str(builder),
                    "XDG_CONFIG_HOME": str(t / "empty"),
                    "XDG_CONFIG_DIRS": str(t / "empty"),
                    "XDG_DATA_HOME": str(t / "empty"),
                    "XDG_DATA_DIRS": str(t / "xdg"),
                }
                if extra_env:
                    env.update(extra_env)
                script = (
                    'HERE="$1"; '
                    'is_rdna2_device() { case "$1" in 0x73bf) return 0 ;; esac; return 1; }; '
                    'source "$HERE/radv-rdna2.sh"; '
                    'NVIDIA_ON=0; SAFE_MODE=0; PROBE_MODE=0; MESA_SELECT=""; USER_BARRIER_PFP_SYNC=""; LOG=/dev/null; '
                    'larp_rdna2_mesa_check; '
                    'printf "OUT|PFP=%s|AUTO=%s|MANAGED=%s|SUMMARY=%s\\n" "${LARP_BARRIER_PFP_SYNC-unset}" "$RDNA2_BARRIER_PFP_AUTO" "$MANAGED_RADV_ICD" "$RDNA2_RADV_SUMMARY"'
                )
                proc = subprocess.Popen(
                    ["bash", "-euo", "pipefail", "-c", script, "test", str(ROOT)],
                    stdin=slave_fd,
                    stdout=slave_fd,
                    stderr=slave_fd,
                    env=env,
                    close_fds=True,
                )
                os.close(slave_fd)
                if send_input:
                    os.write(master_fd, send_input)
                chunks = []
                while True:
                    rlist, _, _ = select.select([master_fd], [], [], 5.0)
                    if not rlist:
                        break
                    try:
                        data = os.read(master_fd, 4096)
                    except OSError:
                        break
                    if not data:
                        break
                    chunks.append(data)
                os.close(master_fd)
                rc = proc.wait(timeout=10)
                return rc, b"".join(chunks).decode("utf-8", errors="replace")

            # Choice 3 (Do nothing): saves ack=<sha256> and auto-enables BARRIER_PFP_SYNC=1;
            # second interactive run must NOT prompt again.
            st3 = t / "state3"
            rc, out = run_with_pty(st3, b"3\n")
            self.assertEqual(rc, 0, out)
            self.assertIn("Choice [1/2/3]", out)
            self.assertIn("OUT|PFP=1|AUTO=1|MANAGED=|", out)

            rc2, out2 = run_with_pty(st3, b"")
            self.assertEqual(rc2, 0, out2)
            self.assertNotIn("Choice [1/2/3]", out2)
            self.assertIn("OUT|PFP=1|AUTO=1|MANAGED=|", out2)

            # Choice 2 (Patch the driver) + confirm y: builds managed patched RADV, sets MANAGED_RADV_ICD,
            # leaves BARRIER_PFP_SYNC off, and reuses managed RADV silently on next launch.
            st2 = t / "state2"
            rc, out = run_with_pty(st2, b"2\ny\n")
            self.assertEqual(rc, 0, out)
            self.assertIn("OUT|PFP=unset|AUTO=0|MANAGED=", out)
            self.assertIn("mesa-26.3.1-larp-pfpsync1/radeon_icd.json", out)

            rc_next, out_next = run_with_pty(st2, b"")
            self.assertEqual(rc_next, 0, out_next)
            self.assertNotIn("Choice [1/2/3]", out_next)
            self.assertIn("OUT|PFP=unset|AUTO=0|MANAGED=", out_next)
            self.assertIn("mesa-26.3.1-larp-pfpsync1/radeon_icd.json", out_next)

            # Choice 1 (Roll back to 26.2.6) + confirm y: builds managed 26.2.6 RADV.
            st1 = t / "state1"
            rc, out = run_with_pty(st1, b"1\ny\n")
            self.assertEqual(rc, 0, out)
            self.assertIn("OUT|PFP=unset|AUTO=0|MANAGED=", out)
            self.assertIn("mesa-26.2.6/radeon_icd.json", out)

            # Explicit VK_DRIVER_FILES must NEVER be overridden by managed RADV.
            explicit_icd = t / "explicit/radeon_icd.json"
            explicit_lib = t / "explicit/libvulkan_radeon.so"
            make_fake_elf(explicit_lib, "Mesa 26.2.6")
            make_icd_json(explicit_icd, str(explicit_lib))
            rc_exp, out_exp = run_with_pty(st2, b"", {"VK_DRIVER_FILES": str(explicit_icd)})
            self.assertEqual(rc_exp, 0, out_exp)
            self.assertIn("OUT|PFP=unset|AUTO=0|MANAGED=|SUMMARY=ok (Mesa 26.2.6)", out_exp)

    def test_rdna2_mesa_fix_reuses_existing_managed_build_and_f10_skips_prompt(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-reuse-") as tmp:
            t = Path(tmp)
            sysfs = t / "sysfs/devices"
            make_fake_sysfs(sysfs, [("0000:03:00.0", "0x1002", "0x73bf", "0x030000", "amdgpu", True)])
            lib = t / "lib/libvulkan_radeon.so"
            make_fake_elf(lib, "Mesa 26.3.1-arch3.5")
            make_icd_json(t / "xdg/vulkan/icd.d/radeon_icd.json", str(lib))
            count_file = t / "builds.log"
            builder = t / "fake-radv-build.sh"
            make_fake_builder(builder, {}, count_file=count_file, write_state=True)
            state_dir = t / "state"
            env = {
                "LARP_TEST_SYSFS": str(sysfs),
                "LARP_RADV_STATE_DIR": str(state_dir),
                "LARP_RADV_BUILDER": str(builder),
                "XDG_CONFIG_HOME": str(t / "empty"),
                "XDG_CONFIG_DIRS": str(t / "empty"),
                "XDG_DATA_HOME": str(t / "empty"),
                "XDG_DATA_DIRS": str(t / "xdg"),
                "RDNA2_MESA_FIX": "patch",
            }
            cmd = (
                'NVIDIA_ON=0; SAFE_MODE=0; PROBE_MODE=0; MESA_SELECT=""; USER_BARRIER_PFP_SYNC=""; LOG=/dev/null; '
                'larp_rdna2_mesa_check; printf "MANAGED=%s|PFP=%s\\n" "$MANAGED_RADV_ICD" "${LARP_BARRIER_PFP_SYNC-unset}"'
            )
            # Launch 1 with RDNA2_MESA_FIX=patch builds once.
            r1 = self.run_bash(cmd, env)
            self.assertEqual(r1.returncode, 0, r1.stderr)
            self.assertIn("mesa-26.3.1-larp-pfpsync1/radeon_icd.json|PFP=unset", r1.stdout)
            self.assertEqual(count_file.read_text().splitlines(), ["patch"])

            # Launch 2 with RDNA2_MESA_FIX=patch MUST reuse the existing valid build (no rebuild).
            r2 = self.run_bash(cmd, env)
            self.assertEqual(r2.returncode, 0, r2.stderr)
            self.assertIn("mesa-26.3.1-larp-pfpsync1/radeon_icd.json|PFP=unset", r2.stdout)
            self.assertEqual(count_file.read_text().splitlines(), ["patch"])

            # Switching to RDNA2_MESA_FIX=rollback builds the rollback driver once, then reuses it.
            env_rb = dict(env, RDNA2_MESA_FIX="rollback")
            r3 = self.run_bash(cmd, env_rb)
            self.assertEqual(r3.returncode, 0, r3.stderr)
            self.assertIn("mesa-26.2.6/radeon_icd.json|PFP=unset", r3.stdout)
            self.assertEqual(count_file.read_text().splitlines(), ["patch", "rollback"])
            r4 = self.run_bash(cmd, env_rb)
            self.assertEqual(r4.returncode, 0, r4.stderr)
            self.assertEqual(count_file.read_text().splitlines(), ["patch", "rollback"])

            # Validation rejects empty sha256, mismatched ICD target, and failing ldd.
            bad_icd = t / "bad/radeon_icd.json"
            good_lib = t / "bad/libvulkan_radeon.so"
            other_lib = t / "bad/other.so"
            good_sha = make_fake_elf(good_lib, "Mesa 26.2.6")
            make_fake_elf(other_lib, "Mesa 26.2.6")
            make_icd_json(bad_icd, str(other_lib))
            r_val = self.run_bash(
                f'larp_radv_managed_valid "{bad_icd}" "{good_lib}" "" && echo EMPTY_OK || echo EMPTY_REJECT; '
                f'larp_radv_managed_valid "{bad_icd}" "{good_lib}" "{good_sha}" && echo MISMATCH_OK || echo MISMATCH_REJECT; '
                f'make_icd="{t / "bad/good_icd.json"}"; '
                f'printf \'{{"ICD":{{"library_path":"%s"}}}}\' "{good_lib}" > "$make_icd"; '
                'ldd() { echo "not a dynamic executable"; return 1; }; '
                f'LARP_TEST_SKIP_LDD=0 larp_radv_managed_valid "$make_icd" "{good_lib}" "{good_sha}" && echo LDD_OK || echo LDD_REJECT',
            )
            self.assertEqual(r_val.returncode, 0, r_val.stderr)
            self.assertEqual(r_val.stdout.splitlines(), ["EMPTY_REJECT", "MISMATCH_REJECT", "LDD_REJECT"])

            # F10 restart (LARP_F10_RESTARTED=1) skips interactive prompt even on a fresh TTY.
            master_fd, slave_fd = pty.openpty()
            st_f10 = t / "state-f10"
            f10_env = {
                "PATH": os.environ["PATH"],
                "HOME": os.environ["HOME"],
                "LANG": "C.UTF-8",
                "LARP_TEST_NO_ETC_VULKAN": "1",
                "LARP_TEST_SKIP_LDD": "1",
                "LARP_TEST_SYSFS": str(sysfs),
                "LARP_RADV_STATE_DIR": str(st_f10),
                "LARP_F10_RESTARTED": "1",
                "XDG_CONFIG_HOME": str(t / "empty"),
                "XDG_CONFIG_DIRS": str(t / "empty"),
                "XDG_DATA_HOME": str(t / "empty"),
                "XDG_DATA_DIRS": str(t / "xdg"),
            }
            proc = subprocess.Popen(
                [
                    "bash", "-euo", "pipefail", "-c",
                    'HERE="$1"; is_rdna2_device() { [ "$1" = 0x73bf ]; }; source "$HERE/radv-rdna2.sh"; '
                    'NVIDIA_ON=0; SAFE_MODE=0; PROBE_MODE=0; MESA_SELECT=""; USER_BARRIER_PFP_SYNC=""; LOG=/dev/null; '
                    'larp_rdna2_mesa_check; printf "F10|PFP=%s|AUTO=%s\\n" "${LARP_BARRIER_PFP_SYNC-unset}" "$RDNA2_BARRIER_PFP_AUTO"',
                    "test", str(ROOT),
                ],
                stdin=slave_fd, stdout=slave_fd, stderr=slave_fd, env=f10_env, close_fds=True,
            )
            os.close(slave_fd)
            chunks = []
            while True:
                rlist, _, _ = select.select([master_fd], [], [], 5.0)
                if not rlist:
                    break
                try:
                    data = os.read(master_fd, 4096)
                except OSError:
                    break
                if not data:
                    break
                chunks.append(data)
            os.close(master_fd)
            self.assertEqual(proc.wait(timeout=10), 0)
            f10_out = b"".join(chunks).decode("utf-8", errors="replace")
            self.assertNotIn("Choice [1/2/3]", f10_out)
            self.assertIn("F10|PFP=1|AUTO=1", f10_out)

    def test_radv_build_instructions_prereqs_and_patch_applies_cleanly(self):
        r = subprocess.run(
            ["bash", str(ROOT / "radv-build.sh"), "rollback", "--instructions"],
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("System-wide Mesa rollback is not automated", r.stderr)
        self.assertIn("-larp-pfpsync1", r.stderr)

        # Verify radv-build.sh checks libzstd (not zstd) and disables xmlconfig for built-in RADV driconf.
        build_sh = (ROOT / "radv-build.sh").read_text()
        self.assertIn("libzstd", build_sh)
        self.assertNotIn("for pkg in libdrm libdrm_amdgpu libelf zstd", build_sh)
        self.assertIn("-Dxmlconfig=disabled", build_sh)

        # Dry-run patches/mesa-radv-rdna2-pfp-sync.patch against the exact Mesa 26.3.x hunk context.
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-patch-") as tmp:
            src_file = Path(tmp) / "src/amd/vulkan/radv_cs.c"
            src_file.parent.mkdir(parents=True)
            src_file.write_text(
                "\n" * 600
                + "   if (gfx_level == GFX10_3 && !(barrier & AC_BARRIER_PFP_SYNC_ME))\n"
                + "      barrier |= AC_BARRIER_CS_PARTIAL_FLUSH;\n"
                + "\n"
                + "   if (gfx_level == GFX10_3 && !is_mec) {\n"
                + "      if (barrier & (AC_BARRIER_SYNC_PS | AC_BARRIER_SYNC_CS | AC_BARRIER_SYNC_RB |\n"
                + "                     AC_BARRIER_SYNC_CP_DMA | AC_BARRIER_SYNC_PFP)) {\n"
                + "         /* placeholder */\n"
                + "      }\n"
                + "   }\n"
            )
            # Apply the real patch to a minimal file matching the exact context in the patch.
            patch_text = (ROOT / "patches/mesa-radv-rdna2-pfp-sync.patch").read_text()
            ctx_lines = []
            for line in patch_text.splitlines():
                if line.startswith(("---", "+++", "@@", "+")):
                    continue
                if line.startswith((" ", "-")):
                    ctx_lines.append(line[1:])
            src_file.write_text("\n".join(ctx_lines) + "\n")
            pr = subprocess.run(
                ["patch", "--dry-run", "-p1", "-d", tmp, "-i", str(ROOT / "patches/mesa-radv-rdna2-pfp-sync.patch")],
                text=True,
                capture_output=True,
            )
            self.assertEqual(pr.returncode, 0, pr.stdout + pr.stderr)

    def test_managed_radv_applies_only_to_wine_not_gamescope(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="radv-e2e-") as tmp:
            t = Path(tmp)
            root = t / "root"
            root.mkdir()
            for name in (
                "launch-linux.sh",
                "launcher-options.sh",
                "launcher-preload.sh",
                "gamescope-session.sh",
                "radv-rdna2.sh",
                "radv-build.sh",
            ):
                dst = root / name
                dst.write_bytes((ROOT / name).read_bytes())
                dst.chmod((ROOT / name).stat().st_mode)
            (root / "bin").mkdir()
            (root / "bin/larp.exe").write_bytes(b"MZ")
            pe64 = bytearray(0x100)
            pe64[0:2] = b"MZ"
            pe64[0x3C:0x40] = (0x80).to_bytes(4, "little")
            pe64[0x80:0x84] = b"PE\x00\x00"
            pe64[0x84:0x86] = (0x8664).to_bytes(2, "little")
            (root / "bin/d3dcompiler_47.dll").write_bytes(bytes(pe64))
            game = t / "game"
            game.mkdir()
            (game / "game_scarlett_master.exe").write_bytes(b"MZ")
            proton = t / "proton"
            (proton / "files/bin").mkdir(parents=True)
            dxvk = proton / "files/lib/wine/dxvk/x86_64-windows"
            dxvk.mkdir(parents=True)
            (dxvk / "dxgi.dll").write_bytes(bytes(pe64))
            vkd3d = proton / "files/lib/wine/vkd3d-proton/x86_64-windows"
            vkd3d.mkdir(parents=True)
            (vkd3d / "d3d12.dll").write_bytes(bytes(pe64))
            (vkd3d / "d3d12core.dll").write_bytes(bytes(pe64))
            sys32 = root / "prefix/drive_c/windows/system32"
            sys32.mkdir(parents=True)
            (root / "prefix/system.reg").write_text("WINE REGISTRY Version 2\n")
            (root / "prefix/.larp-proton-runner").write_text(f"{proton.resolve()}|\n")
            (sys32 / "kernel32.dll").write_bytes(bytes(pe64))
            (sys32 / "d3dcompiler_47.dll").write_bytes(bytes(pe64))
            wine_rec = t / "wine.rec"
            gs_rec = t / "gs.rec"
            wine = proton / "files/bin/wine"
            wine.write_text(
                "#!/usr/bin/env bash\n"
                f'printf "WINE_VK=%s|WINE_PFP=%s\\n" "${{VK_DRIVER_FILES-unset}}" "${{LARP_BARRIER_PFP_SYNC-unset}}" > "{wine_rec}"\n'
                "exit 0\n"
            )
            wine.chmod(0o755)
            ws = proton / "files/bin/wineserver"
            ws.write_text("#!/usr/bin/env bash\nexit 0\n")
            ws.chmod(0o755)
            tools = t / "tools"
            tools.mkdir()
            gs = tools / "gamescope"
            gs.write_text(
                "#!/usr/bin/env bash\n"
                f'printf "GS_VK=%s\\n" "${{VK_DRIVER_FILES-unset}}" > "{gs_rec}"\n'
                'while [ $# -gt 0 ]; do\n'
                '  if [ "$1" = "--" ]; then shift; break; fi\n'
                '  shift\n'
                'done\n'
                'exec "$@"\n'
            )
            gs.chmod(0o755)

            sysfs = t / "sysfs/devices"
            make_fake_sysfs(sysfs, [("0000:03:00.0", "0x1002", "0x73bf", "0x030000", "amdgpu", True)])
            managed_lib = root / "deps/radv/mesa-26.3.1-larp-pfpsync1/libvulkan_radeon.so"
            managed_sha = make_fake_elf(managed_lib, "Mesa 26.3.1-larp-pfpsync1")
            managed_icd = root / "deps/radv/mesa-26.3.1-larp-pfpsync1/radeon_icd.json"
            make_icd_json(managed_icd, str(managed_lib))
            (root / "deps/radv/state").write_text(
                f"managed_icd={managed_icd}\n"
                f"managed_lib={managed_lib}\n"
                "managed_mode=patch\n"
                f"managed_sha256={managed_sha}\n"
                "managed_version=Mesa 26.3.1-larp-pfpsync1\n"
            )
            env = {
                "PATH": f"{tools}:{os.environ['PATH']}",
                "HOME": os.environ["HOME"],
                "LANG": "C.UTF-8",
                "GAME_DIR": str(game),
                "PROTON": str(proton),
                "VKD3D_DIR": "proton",
                "LARP_NO_NETNS": "1",
                "NVIDIA": "0",
                "GAMESCOPE": "1",
                "GAMESCOPE_RESOLUTION": "1280x720",
                "GAMESCOPE_OUTPUT": "1920x1080",
                "GAMESCOPE_REFRESH": "60",
                "LARP_TEST_SYSFS": str(sysfs),
                "LARP_TEST_SKIP_LDD": "1",
                "LARP_TEST_NO_ETC_VULKAN": "1",
            }
            r = subprocess.run(
                ["bash", str(root / "launch-linux.sh")],
                env=env,
                stdin=subprocess.DEVNULL,
                text=True,
                capture_output=True,
                timeout=15,
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(gs_rec.read_text().strip(), "GS_VK=unset")
            self.assertEqual(wine_rec.read_text().strip(), f"WINE_VK={managed_icd}|WINE_PFP=unset")


if __name__ == "__main__":
    unittest.main()
