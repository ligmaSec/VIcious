#!/usr/bin/env python3
"""Unit tests for build.sh --deps-only and launch-linux.sh / start.sh prebuilt setup."""

import os
from pathlib import Path
import pty
import select
import shutil
import stat
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
PE64 = b"MZ" + bytes(58) + (64).to_bytes(4, "little") + b"PE\0\0\x64\x86" + bytes(64)
XESS_FILES = ("LICENSE.txt", "third-party-programs.txt", "libxess.dll", "libxell.dll", "libxess_fg.dll")


def make_minimal_posix_path(bin_dir: Path, fail_download: bool = True) -> str:
    """Build a PATH containing only basic POSIX utilities (no cargo/clang-cl/lld-link/llvm-lib/dxc/xwin)."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    needed = (
        "awk", "basename", "bash", "cat", "chmod", "cmp", "cp", "cut", "date", "dirname",
        "env", "find", "grep", "head", "install", "ln", "ls", "mkdir", "mktemp", "mv",
        "od", "printf", "pwd", "readlink", "realpath", "rm", "rmdir", "sed", "sh",
        "sha256sum", "sort", "tail", "tar", "tr", "true", "uname", "wc",
    )
    for name in needed:
        src = shutil.which(name)
        if src:
            dst = bin_dir / name
            if not dst.exists():
                dst.symlink_to(src)
    if fail_download:
        for net_tool in ("curl", "wget"):
            stub = bin_dir / net_tool
            stub.write_text(
                f"#!/bin/sh\necho 'UNEXPECTED_DOWNLOAD {net_tool} '\"$*\" >&2\nexit 99\n",
                encoding="utf-8",
            )
            stub.chmod(0o755)
    return str(bin_dir)


def copy_script(src_name: str, dst_dir: Path) -> Path:
    dst = dst_dir / src_name
    shutil.copy2(ROOT / src_name, dst)
    dst.chmod(dst.stat().st_mode | stat.S_IXUSR)
    return dst


def run_with_pty(cmd, env, cwd, timeout=15):
    """Run cmd attached to a pseudo-terminal so [ -t 0 ] is true in bash."""
    master_fd, slave_fd = pty.openpty()
    proc = None
    try:
        proc = subprocess.Popen(
            cmd,
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            env=env,
            cwd=cwd,
            close_fds=True,
        )
        os.close(slave_fd)
        slave_fd = -1
        chunks = []
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                proc.kill()
                proc.wait(timeout=5)
                raise subprocess.TimeoutExpired(cmd, timeout, output=b"".join(chunks))
            rlist, _, _ = select.select([master_fd], [], [], min(0.2, remaining))
            if rlist:
                try:
                    data = os.read(master_fd, 4096)
                except OSError:
                    break
                if not data:
                    break
                chunks.append(data)
            elif proc.poll() is not None:
                # Drain any remaining bytes.
                while time.monotonic() < deadline:
                    rlist2, _, _ = select.select([master_fd], [], [], 0.05)
                    if not rlist2:
                        break
                    try:
                        data = os.read(master_fd, 4096)
                    except OSError:
                        break
                    if not data:
                        break
                    chunks.append(data)
                break
        remaining = max(0.1, deadline - time.monotonic())
        rc = proc.wait(timeout=remaining)
        return rc, b"".join(chunks).decode("utf-8", errors="replace")
    except Exception:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        raise
    finally:
        if slave_fd != -1:
            os.close(slave_fd)
        os.close(master_fd)


class BuildDepsOnlyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        (ROOT / "cache/build-work").mkdir(parents=True, exist_ok=True)

    def make_prebuilt_dir(self):
        td = tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="linux-setup-")
        self.addCleanup(td.cleanup)
        root = Path(td.name)
        copy_script("build.sh", root)
        (root / "bin" / "shader-replace").mkdir(parents=True)
        (root / "bin" / "larp.exe").write_bytes(PE64)
        min_path = make_minimal_posix_path(root / "_minpath", fail_download=True)
        return root, min_path

    def test_deps_only_works_without_toolchain_and_respects_declined_licenses(self):
        for flag in ("--deps-only", "--setup"):
            with self.subTest(flag=flag):
                root, min_path = self.make_prebuilt_dir()
                env = {
                    "PATH": min_path,
                    "HOME": str(root),
                    "D3DCOMPILER_ACCEPT_LICENSE": "0",
                    "FSR_ACCEPT_LICENSE": "0",
                    "DLSS_ACCEPT_LICENSE": "0",
                    "STREAMLINE_ACCEPT_LICENSE": "0",
                    "XESS_ACCEPT_LICENSE": "0",
                }
                res = subprocess.run(
                    ["bash", str(root / "build.sh"), flag],
                    stdin=subprocess.DEVNULL,
                    env=env,
                    cwd=root,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertNotIn("UNEXPECTED_DOWNLOAD", res.stderr)
                self.assertNotIn("required build tool", res.stderr)
                lic = (root / "deps" / ".licenses").read_text(encoding="utf-8")
                for key in ("d3dcompiler", "xess", "fsr", "dlss", "streamline"):
                    self.assertIn(f"{key}=0\n", lic)

    def test_deps_only_noninteractive_never_hangs_or_downloads(self):
        root, min_path = self.make_prebuilt_dir()
        env = {"PATH": min_path, "HOME": str(root)}
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only"],
            stdin=subprocess.DEVNULL,
            env=env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertNotIn("UNEXPECTED_DOWNLOAD", res.stderr)
        self.assertFalse((root / "deps" / ".licenses").exists())

    def test_deps_only_honors_saved_declines_without_downloading(self):
        root, min_path = self.make_prebuilt_dir()
        (root / "deps").mkdir(parents=True)
        (root / "deps" / ".licenses").write_text(
            "d3dcompiler=0\nxess=0\nfsr=0\ndlss=0\nstreamline=0\n", encoding="utf-8"
        )
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only"],
            stdin=subprocess.DEVNULL,
            env={"PATH": min_path, "HOME": str(root)},
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertNotIn("UNEXPECTED_DOWNLOAD", res.stderr)

    def test_deps_only_prompt_licenses_open_pipe_never_hangs_or_consumes_y(self):
        root, min_path = self.make_prebuilt_dir()
        env = {"PATH": min_path, "HOME": str(root)}
        # 1) Open stdin pipe that stays open: must return promptly without blocking.
        proc = subprocess.Popen(
            ["bash", str(root / "build.sh"), "--deps-only", "--prompt-licenses"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=root,
            text=True,
        )
        try:
            rc = proc.wait(timeout=5)
        finally:
            if proc.poll() is None:
                proc.kill()
            if proc.stdin:
                proc.stdin.close()
        stderr = proc.stderr.read() if proc.stderr else ""
        if proc.stdout:
            proc.stdout.close()
        if proc.stderr:
            proc.stderr.close()
        self.assertEqual(rc, 0, stderr)
        self.assertNotIn("UNEXPECTED_DOWNLOAD", stderr)
        self.assertFalse((root / "deps" / ".licenses").exists())

        # 2) Piped "y" lines on non-TTY stdin must never authorize downloads.
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only", "--prompt-licenses"],
            input="y\ny\ny\ny\ny\n",
            env=env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=5,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertNotIn("UNEXPECTED_DOWNLOAD", res.stderr)
        self.assertFalse((root / "deps" / ".licenses").exists())

    def test_deps_only_failed_update_of_older_managed_d3dcompiler_fails_and_preserves_old_dll(self):
        root, min_path = self.make_prebuilt_dir()
        deps = root / "deps"
        deps.mkdir(parents=True)
        old_dll = deps / "d3dcompiler_47.dll"
        old_bytes = PE64 + b"OLDER-MANAGED-VERSION"
        old_dll.write_bytes(old_bytes)
        (deps / "d3dcompiler_47.dll.fetched-by-build.sh").write_text("0" * 64 + "\n", encoding="utf-8")
        env = {
            "PATH": min_path,
            "HOME": str(root),
            "D3DCOMPILER_ACCEPT_LICENSE": "1",
            "FSR_ACCEPT_LICENSE": "0",
            "DLSS_ACCEPT_LICENSE": "0",
            "STREAMLINE_ACCEPT_LICENSE": "0",
            "XESS_ACCEPT_LICENSE": "0",
        }
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only"],
            stdin=subprocess.DEVNULL,
            env=env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("could not fetch a native d3dcompiler_47.dll", res.stderr)
        self.assertEqual(old_dll.read_bytes(), old_bytes)

    def test_deps_only_fails_when_accepted_d3dcompiler_download_fails(self):
        root, min_path = self.make_prebuilt_dir()
        env = {
            "PATH": min_path,
            "HOME": str(root),
            "D3DCOMPILER_ACCEPT_LICENSE": "1",
            "FSR_ACCEPT_LICENSE": "0",
            "DLSS_ACCEPT_LICENSE": "0",
            "STREAMLINE_ACCEPT_LICENSE": "0",
            "XESS_ACCEPT_LICENSE": "0",
        }
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only"],
            stdin=subprocess.DEVNULL,
            env=env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("could not fetch a native d3dcompiler_47.dll", res.stderr)

    def test_deps_only_rejects_invalid_explicit_d3dcompiler_47(self):
        root, min_path = self.make_prebuilt_dir()
        bad_dll = root / "bad.dll"
        bad_dll.write_bytes(b"not a pe")
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only"],
            stdin=subprocess.DEVNULL,
            env={"PATH": min_path, "HOME": str(root), "D3DCOMPILER_47": str(bad_dll)},
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("not a 64-bit Windows PE DLL", res.stderr)

    def test_deps_only_syncs_xess_beside_target_exe_and_supports_deploy_dir(self):
        root, min_path = self.make_prebuilt_dir()
        # Pre-seed valid local runtime libraries (simulating already-downloaded files).
        (root / "deps").mkdir(parents=True)
        (root / "deps" / "d3dcompiler_47.dll").write_bytes(PE64)
        for folder, dlls in (
            ("fsr", ("amd_fidelityfx_loader_dx12.dll", "amd_fidelityfx_upscaler_dx12.dll", "amd_fidelityfx_framegeneration_dx12.dll")),
            ("dlss", ("nvngx_dlss.dll",)),
            ("streamline", ("sl.interposer.dll", "sl.common.dll", "sl.dlss_g.dll", "sl.reflex.dll", "sl.pcl.dll", "nvngx_dlssg.dll", "nvngx_dlssd.dll")),
        ):
            d = root / "bin" / folder
            d.mkdir(parents=True)
            for dll in dlls:
                (d / dll).write_bytes(PE64)
        xess_dir = root / "bin" / "xess"
        xess_dir.mkdir(parents=True)
        for name in XESS_FILES:
            (xess_dir / name).write_bytes(PE64 if name.endswith(".dll") else b"notice\n")

        # 1) Without --deploy: syncs XeSS beside an existing target/.../release/larp.exe.
        rel_dir = root / "target" / "x86_64-pc-windows-msvc" / "release"
        rel_dir.mkdir(parents=True)
        (rel_dir / "larp.exe").write_bytes(PE64)
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only"],
            stdin=subprocess.DEVNULL,
            env={"PATH": min_path, "HOME": str(root)},
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertNotIn("UNEXPECTED_DOWNLOAD", res.stderr)
        self.assertCountEqual([p.name for p in (rel_dir / "xess").iterdir()], XESS_FILES)

        # 2) With --deploy: copies runtime DLLs into the target deploy dir without a compiler.
        deploy = root / "deployed"
        res = subprocess.run(
            ["bash", str(root / "build.sh"), "--deps-only", "--deploy", str(deploy)],
            stdin=subprocess.DEVNULL,
            env={"PATH": min_path, "HOME": str(root)},
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue((deploy / "d3dcompiler_47.dll").is_file())
        self.assertTrue((deploy / "fsr" / "amd_fidelityfx_loader_dx12.dll").is_file())
        self.assertTrue((deploy / "dlss" / "nvngx_dlss.dll").is_file())
        self.assertTrue((deploy / "streamline" / "sl.interposer.dll").is_file())
        self.assertCountEqual([p.name for p in (deploy / "xess").iterdir()], XESS_FILES)


class StartShPrebuiltSetupTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        (ROOT / "cache/build-work").mkdir(parents=True, exist_ok=True)

    def make_prebuilt_fixture(self, stub_build: bool = False):
        td = tempfile.TemporaryDirectory(dir=ROOT / "cache/build-work", prefix="start-setup-")
        self.addCleanup(td.cleanup)
        root = Path(td.name)
        for name in ("start.sh", "launch-linux.sh", "launcher-options.sh"):
            copy_script(name, root)
        if not stub_build:
            copy_script("build.sh", root)
        else:
            stub = root / "build.sh"
            stub.write_text(
                """#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
printf '%s\\n' "$*" >> "$HERE/setup-invocations.log"
mkdir -p "$HERE/deps" "$HERE/bin/fsr" "$HERE/bin/dlss" "$HERE/bin/streamline" "$HERE/bin/xess"
printf 'd3dcompiler=1\\nxess=1\\nfsr=1\\ndlss=1\\nstreamline=1\\n' > "$HERE/deps/.licenses"
cp "$HERE/bin/larp.exe" "$HERE/deps/d3dcompiler_47.dll"
""",
                encoding="utf-8",
            )
            stub.chmod(0o755)

        (root / "bin" / "shader-replace").mkdir(parents=True)
        (root / "bin" / "larp.exe").write_bytes(PE64)

        # Fake game dir
        game_dir = root / "game"
        game_dir.mkdir()
        (game_dir / "game_scarlett_master.exe").write_bytes(PE64)

        # Fake Proton with DXVK dxgi.dll + fake wine/wineserver that records env & exits 0
        proton = root / "proton"
        (proton / "files" / "bin").mkdir(parents=True)
        (proton / "files" / "lib" / "wine" / "dxvk" / "x86_64-windows").mkdir(parents=True)
        (proton / "files" / "lib" / "wine" / "dxvk" / "x86_64-windows" / "dxgi.dll").write_bytes(PE64)
        (proton / "version").write_text("1 GE-Proton11-14\n", encoding="utf-8")

        wine_bin = proton / "files" / "bin" / "wine"
        wine_bin.write_text(
            f"""#!/usr/bin/env bash
if [ "${{1:-}}" = "wineboot" ]; then
  mkdir -p "$WINEPREFIX/drive_c/windows/system32"
  printf 'reg\\n' > "$WINEPREFIX/system.reg"
  cp "{root / 'bin' / 'larp.exe'}" "$WINEPREFIX/drive_c/windows/system32/kernel32.dll"
  exit 0
fi
{{
  printf 'EXE=%s\\n' "${{1:-}}"
  printf 'LARP_FSR_PATH=%s\\n' "${{LARP_FSR_PATH:-}}"
  printf 'LARP_DLSS_PATH=%s\\n' "${{LARP_DLSS_PATH:-}}"
  printf 'LARP_STREAMLINE_DIR=%s\\n' "${{LARP_STREAMLINE_DIR:-}}"
  printf 'HAS_SYS32_D3DC=%s\\n' "$([ -f "$WINEPREFIX/drive_c/windows/system32/d3dcompiler_47.dll" ] && echo 1 || echo 0)"
}} > "{root / 'wine-launch.env'}"
exit 0
""",
            encoding="utf-8",
        )
        wine_bin.chmod(0o755)
        ws_bin = proton / "files" / "bin" / "wineserver"
        ws_bin.write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
        ws_bin.chmod(0o755)

        # Pre-seed prefix so wineboot is fast and deterministic.
        sys32 = root / "prefix" / "drive_c" / "windows" / "system32"
        sys32.mkdir(parents=True)
        (root / "prefix" / "system.reg").write_text("reg\n", encoding="utf-8")
        (sys32 / "kernel32.dll").write_bytes(PE64)
        (root / "prefix" / ".larp-proton-runner").write_text(
            f"{proton.resolve()}|1 GE-Proton11-14\n", encoding="utf-8"
        )

        return root, game_dir, proton

    def test_start_setup_and_check_config_in_prebuilt_dir(self):
        root, _, _ = self.make_prebuilt_fixture(stub_build=False)
        min_path = make_minimal_posix_path(root / "_minpath", fail_download=True)
        base_env = {
            "PATH": min_path,
            "HOME": str(root),
            "D3DCOMPILER_ACCEPT_LICENSE": "0",
            "FSR_ACCEPT_LICENSE": "0",
            "DLSS_ACCEPT_LICENSE": "0",
            "STREAMLINE_ACCEPT_LICENSE": "0",
            "XESS_ACCEPT_LICENSE": "0",
        }

        # --check-config works with zero side effects.
        r_cfg = subprocess.run(
            ["bash", str(root / "start.sh"), "--check-config"],
            stdin=subprocess.DEVNULL,
            env=base_env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(r_cfg.returncode, 0, r_cfg.stderr)
        self.assertIn("GAME_DIR=(auto)", r_cfg.stdout)
        self.assertFalse((root / "deps" / ".licenses").exists())

        # --setup runs build.sh --deps-only without needing GAME_DIR, PROTON, or compilers.
        r_setup = subprocess.run(
            ["bash", str(root / "start.sh"), "--setup"],
            stdin=subprocess.DEVNULL,
            env=base_env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(r_setup.returncode, 0, r_setup.stderr)
        self.assertNotIn("UNEXPECTED_DOWNLOAD", r_setup.stderr)
        self.assertTrue((root / "deps" / ".licenses").is_file())

    def test_start_setup_forwards_prompt_licenses_and_reinstall(self):
        root, _, _ = self.make_prebuilt_fixture(stub_build=True)
        r = subprocess.run(
            ["bash", str(root / "start.sh"), "--setup", "--prompt-licenses", "--reinstall"],
            stdin=subprocess.DEVNULL,
            env={"PATH": os.environ["PATH"], "HOME": str(root)},
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        log = (root / "setup-invocations.log").read_text(encoding="utf-8").strip()
        self.assertEqual(log, "--deps-only --prompt-licenses --reinstall")
        self.assertFalse((root / "wine-launch.env").exists())

    def test_noninteractive_start_never_triggers_auto_setup_or_hangs(self):
        root, game_dir, proton = self.make_prebuilt_fixture(stub_build=True)
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(root),
            "GAME_DIR": str(game_dir),
            "PROTON": str(proton),
            "NVIDIA": "0",
            "LARP_NO_NETNS": "1",
        }
        r = subprocess.run(
            ["bash", str(root / "start.sh")],
            stdin=subprocess.DEVNULL,
            env=env,
            cwd=root,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse((root / "setup-invocations.log").exists())
        self.assertTrue((root / "wine-launch.env").is_file())

    def test_interactive_first_run_auto_setup_installs_and_runs_once(self):
        root, game_dir, proton = self.make_prebuilt_fixture(stub_build=True)
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(root),
            "GAME_DIR": str(game_dir),
            "PROTON": str(proton),
            "NVIDIA": "0",
            "LARP_NO_NETNS": "1",
        }
        # First interactive run: deps/.licenses & d3dcompiler_47.dll absent -> runs build.sh --deps-only once.
        rc, out = run_with_pty(["bash", str(root / "start.sh")], env=env, cwd=root)
        self.assertEqual(rc, 0, out)
        invocations = (root / "setup-invocations.log").read_text(encoding="utf-8").splitlines()
        self.assertEqual(invocations, ["--deps-only"])
        wine_env = (root / "wine-launch.env").read_text(encoding="utf-8")
        self.assertIn("HAS_SYS32_D3DC=1\n", wine_env)
        self.assertIn("LARP_FSR_PATH=Z:", wine_env)
        self.assertIn("\\bin\\fsr\n", wine_env)
        self.assertIn("LARP_DLSS_PATH=Z:", wine_env)
        self.assertIn("\\bin\\dlss\n", wine_env)
        self.assertIn("LARP_STREAMLINE_DIR=Z:", wine_env)
        self.assertIn("\\bin\\streamline\n", wine_env)

        # Second interactive run: deps/.licenses now exists -> must NOT invoke setup again.
        rc2, out2 = run_with_pty(["bash", str(root / "start.sh")], env=env, cwd=root)
        self.assertEqual(rc2, 0, out2)
        invocations2 = (root / "setup-invocations.log").read_text(encoding="utf-8").splitlines()
        self.assertEqual(invocations2, ["--deps-only"])

        # Explicit --prompt-licenses re-runs setup before launch.
        rc3, out3 = run_with_pty(["bash", str(root / "start.sh"), "--prompt-licenses"], env=env, cwd=root)
        self.assertEqual(rc3, 0, out3)
        invocations3 = (root / "setup-invocations.log").read_text(encoding="utf-8").splitlines()
        self.assertEqual(invocations3, ["--deps-only", "--deps-only --prompt-licenses"])

    def test_interactive_safe_mode_and_f10_restart_skip_auto_setup(self):
        for label, extra_args, extra_env in (
            ("safe", ["--safe"], {}),
            ("f10_restart", [], {"LARP_F10_RESTARTED": "1"}),
        ):
            with self.subTest(label=label):
                root, game_dir, proton = self.make_prebuilt_fixture(stub_build=True)
                env = {
                    "PATH": os.environ["PATH"],
                    "HOME": str(root),
                    "GAME_DIR": str(game_dir),
                    "PROTON": str(proton),
                    "NVIDIA": "0",
                    "LARP_NO_NETNS": "1",
                    **extra_env,
                }
                rc, out = run_with_pty(["bash", str(root / "start.sh"), *extra_args], env=env, cwd=root)
                self.assertEqual(rc, 0, out)
                self.assertFalse((root / "setup-invocations.log").exists())

    def test_f10_restart_args_strip_one_shot_setup_flags(self):
        script = (
            'source "$1/launcher-options.sh"; '
            'larp_restart_args restart --setup --prompt-licenses --reinstall --game-dir /g --gamescope; '
            'printf "%s|" "${LARP_RESTART_ARGS[@]}"'
        )
        r = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", script, "test", str(ROOT)],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout, "--game-dir|/g|--gamescope|")


if __name__ == "__main__":
    unittest.main()
