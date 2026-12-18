#!/usr/bin/env python3
"""Check reuse of local DXC without downloading or changing its directory."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
ROOT = Path(__file__).resolve().parents[1]
FUNCTION = re.search(r'(?ms)^dxc_usable\(\) \{.*?^\}', (ROOT/'build.sh').read_text()).group(0)
class DxcTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        (ROOT/"cache/build-work").mkdir(parents=True, exist_ok=True)
    def run_check(self, code=0, library=True, executable=True):
        with tempfile.TemporaryDirectory(dir=ROOT/'cache/build-work', prefix='dxc-test-') as folder:
            root=Path(folder);(root/'bin').mkdir();(root/'lib').mkdir()
            compiler=root/'bin/dxc';compiler.write_text(f'#!/bin/sh\n[ "$1" = --version ] || exit 99\nexit {code}\n');compiler.chmod(0o755 if executable else 0o644)
            if library:(root/'lib/libdxcompiler.so').write_bytes(b'test fixture')
            before={str(p.relative_to(root)):p.read_bytes() for p in root.rglob('*') if p.is_file()}
            result=subprocess.run(['bash','-c',FUNCTION+'\ndxc_usable'],env={**os.environ,'DXC_DIR':str(root)},capture_output=True,text=True)
            after={str(p.relative_to(root)):p.read_bytes() for p in root.rglob('*') if p.is_file()}
            self.assertEqual(before,after)
            self.assertFalse((root/'.fetched-by-build.sh').exists())
            return result.returncode
    def test_manual_install_without_download_stamp(self):self.assertEqual(self.run_check(),0)
    def test_broken_compiler_is_rejected(self):self.assertNotEqual(self.run_check(code=1),0)
    def test_incomplete_install_is_rejected(self):self.assertNotEqual(self.run_check(library=False),0)
    def test_non_executable_compiler_is_rejected(self):self.assertNotEqual(self.run_check(executable=False),0)

class PrecompiledTests(unittest.TestCase):
    def test_only_current_replacements_can_build_without_dxc(self):
        script = (ROOT / 'build.sh').read_text()
        block = script[script.index('stale_replacement() {'):script.index("# The F10 menu's optional run-time pieces")]
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            out = root / 'target/shader-replace'
            sources = root / 'shaders/replace'
            hdr = root / 'crates/larp-gpu/src/hdr/renodx'
            for directory in (out, sources, hdr):
                directory.mkdir(parents=True)
            source = sources / '1234567890abcdef.compute.hlsl'
            replacement = out / '1234567890abcdef.compute.dxil'
            replacement_2m = out / '1234567890abcdef.compute.2m.dxil'
            def write(path, stamp):
                path.write_bytes(b'fixture')
                os.utime(path, (stamp, stamp))
            def check(fails):
                code = """
dxc_usable() { return 1; }
fetch_dxc() { return 1; }
command() { return 1; }
""" + block
                env = {'HERE': folder, 'SHADER_OUT': str(out), 'DXC_FETCH': '0', 'PATH': os.environ['PATH']}
                result = subprocess.run(['bash', '-euo', 'pipefail', '-c', code], env=env, text=True, capture_output=True)
                self.assertEqual(result.returncode, int(fails), result.stderr)
                self.assertIn('DXC_FETCH=0', result.stderr)
                self.assertIn('DXC=/path/to/dxc' if fails else 'Building without HDR', result.stderr)
            write(source, 100)
            check(True)
            write(replacement, 200)
            check(True)
            write(replacement_2m, 200)
            check(False)
            write(source, 300)
            check(True)
            write(replacement, 400)
            write(replacement_2m, 400)
            write(root / 'shaders/shared.hlsli', 500)
            check(True)
            write(replacement, 600)
            write(replacement_2m, 600)
            write(hdr / 'shared.hlsl', 700)
            check(True)
            write(replacement, 800)
            write(replacement_2m, 800)
            check(False)
            build_rs = root / 'apps/larp/build.rs'
            build_rs.parent.mkdir(parents=True, exist_ok=True)
            write(build_rs, 850)
            check(True)
            write(replacement, 860)
            write(replacement_2m, 860)
            check(False)

            # Nested rr_bypass compute replacements must also be present and current.
            rr_src_dir = sources / 'rr_bypass'
            rr_out_dir = out / 'rr_bypass'
            rr_src_dir.mkdir(parents=True)
            rr_out_dir.mkdir(parents=True)
            rr_source = rr_src_dir / '04e36794ef6fdf63.compute.hlsl'
            rr_replacement = rr_out_dir / '04e36794ef6fdf63.compute.dxil'
            write(rr_source, 900)
            check(True)
            write(rr_replacement, 950)
            check(False)
            write(rr_source, 1000)
            check(True)
            write(rr_replacement, 1050)
            check(False)
            write(rr_src_dir / 'local_shadowmask_onetap.hlsli', 1100)
            # Refresh the top-level output first so the assertion isolates nested include invalidation.
            write(replacement, 1150)
            write(replacement_2m, 1150)
            check(True)
            write(rr_replacement, 1150)
            check(False)

            pixel = sources / '1234567890abcdef.pixel.hlsl'
            pixel.write_text('#ifdef LARP_PACKED_HALVES\n#endif\n')
            os.utime(pixel, (1200, 1200))
            os.utime(sources, (1200, 1200))
            write(out / '1234567890abcdef.pixel.dxil', 1300)
            write(out / '1234567890abcdef.pixel.2m.dxil', 1300)
            packed = out / '1234567890abcdef.pixel.packed.dxil'
            packed_2m = out / '1234567890abcdef.pixel.packed.2m.dxil'
            check(True)
            write(packed, 1190)
            write(packed_2m, 1190)
            check(True)
            write(packed, 1300)
            check(True)
            write(packed_2m, 1300)
            check(False)
            sibling = sources / '1234567890abcdef.pixel.packed.hlsl'
            write(sibling, 1400)
            os.utime(sources, (1400, 1400))
            check(True)
            write(packed, 1500)
            write(packed_2m, 1500)
            check(False)
            sibling.unlink()
            os.utime(sources, (1600, 1600))
            check(True)
            write(packed, 1700)
            write(packed_2m, 1700)
            check(False)

            # Opt-in compute 4x sun-shadow supersample (.ss4x / .ss4x.2m) variants must also be current.
            sun_ss = sources / 'abcdef1234567890.compute.hlsl'
            sun_ss.write_text('#ifdef LARP_SUN_SUPERSAMPLE\n#endif\n')
            os.utime(sun_ss, (1750, 1750))
            os.utime(sources, (1750, 1750))
            write(packed, 1800)
            write(packed_2m, 1800)
            write(out / 'abcdef1234567890.compute.dxil', 1800)
            write(out / 'abcdef1234567890.compute.2m.dxil', 1800)
            check(True)
            write(out / 'abcdef1234567890.compute.ss4x.dxil', 1800)
            check(True)
            write(out / 'abcdef1234567890.compute.ss4x.2m.dxil', 1800)
            check(False)

    def test_nested_and_packed_seeding_preserves_timestamps_and_rejects_dirty_stale_seed(self):
        script = (ROOT / 'build.sh').read_text()
        block = script[
            script.index('# Use an existing dxc when available; otherwise seed precompiled replacement'):
            script.index("# The F10 menu's optional run-time pieces")
        ]
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            out = root / 'target/shader-replace'
            sources = root / 'shaders/replace'
            rr_src = sources / 'rr_bypass'
            seed = root / 'seed'
            seed_rr = seed / 'rr_bypass'
            hdr = root / 'crates/larp-gpu/src/hdr/renodx'
            for directory in (out, rr_src, seed_rr, hdr):
                directory.mkdir(parents=True)

            def write(path, stamp, data=b'fixture'):
                path.write_bytes(data)
                os.utime(path, (stamp, stamp))

            top_hlsl = sources / '1234567890abcdef.compute.hlsl'
            rr_hlsl = rr_src / '04e36794ef6fdf63.compute.hlsl'
            poisson_hlsl = rr_src / 'b1eb5db361c10621.compute.hlsl'
            write(top_hlsl, 200, b'top')
            write(rr_hlsl, 200, b'rr-v1')
            write(poisson_hlsl, 200, b'poisson-v1')
            subprocess.run(['git', '-C', folder, 'init', '-q'], check=True)
            subprocess.run(['git', '-C', folder, 'config', 'user.email', 'test@example.invalid'], check=True)
            subprocess.run(['git', '-C', folder, 'config', 'user.name', 'Test'], check=True)
            subprocess.run(['git', '-C', folder, 'add', 'shaders/replace'], check=True)
            subprocess.run(['git', '-C', folder, 'commit', '-q', '-m', 'init'], check=True)

            # Older precompiled seeds (mtime 100) + Poisson primary digest sidecar + obsolete orphan seeds.
            write(seed / '1234567890abcdef.compute.dxil', 100, b'seed-top')
            write(seed / '1234567890abcdef.compute.2m.dxil', 100, b'seed-top-2m')
            write(seed_rr / '04e36794ef6fdf63.compute.dxil', 100, b'seed-rr-old')
            write(seed_rr / 'b1eb5db361c10621.compute.dxil', 100, b'seed-poisson-old')
            write(seed_rr / 'b1eb5db361c10621.compute.primary.sha256', 100, b'a' * 64 + b'\n')
            write(seed_rr / 'deadbeefdeadbeef.compute.dxil', 100, b'seed-orphan')
            write(seed_rr / 'deadbeefdeadbeef.compute.primary.sha256', 100, b'b' * 64 + b'\n')

            def run_seed_and_preflight():
                code = """
dxc_usable() { return 1; }
fetch_dxc() { return 1; }
command() {
  if [ "${1:-}" = "-v" ] && [ "${2:-}" = "dxc" ]; then return 1; fi
  builtin command "$@"
}
""" + block
                env = {
                    'HERE': folder,
                    'SHADER_OUT': str(out),
                    'SHADER_REPLACE_DIR': str(seed),
                    'DXC_FETCH': '0',
                    'DXC_DIR': str(root / 'no-dxc'),
                    'PATH': os.environ['PATH'],
                }
                return subprocess.run(['bash', '-euo', 'pipefail', '-c', code], env=env, text=True, capture_output=True)

            # 1. Dirty nested HLSL + unverified seed (even with newer mtime) must ignore the seed and fail preflight.
            write(rr_hlsl, 300, b'rr-v2-dirty')
            os.utime(seed / '1234567890abcdef.compute.dxil', (9999, 9999))
            os.utime(seed / '1234567890abcdef.compute.2m.dxil', (9999, 9999))
            os.utime(seed_rr / '04e36794ef6fdf63.compute.dxil', (9999, 9999))
            os.utime(seed_rr / 'b1eb5db361c10621.compute.dxil', (9999, 9999))
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertFalse((out / '1234567890abcdef.compute.dxil').exists())
            self.assertFalse((out / '1234567890abcdef.compute.2m.dxil').exists())
            self.assertFalse((out / 'rr_bypass/04e36794ef6fdf63.compute.dxil').exists())
            self.assertFalse((out / 'rr_bypass/deadbeefdeadbeef.compute.dxil').exists())
            os.utime(seed / '1234567890abcdef.compute.dxil', (100, 100))
            os.utime(seed / '1234567890abcdef.compute.2m.dxil', (100, 100))
            os.utime(seed_rr / '04e36794ef6fdf63.compute.dxil', (100, 100))
            os.utime(seed_rr / 'b1eb5db361c10621.compute.dxil', (100, 100))

            # 2. A newer locally compiled nested DXIL and sidecar must not be overwritten by an unverified seed,
            # while orphan local sidecars/DXILs are pruned.
            (out / 'rr_bypass').mkdir(parents=True, exist_ok=True)
            write(out / '1234567890abcdef.compute.dxil', 400, b'local-top')
            write(out / '1234567890abcdef.compute.2m.dxil', 400, b'local-top-2m')
            write(out / 'rr_bypass/04e36794ef6fdf63.compute.dxil', 400, b'local-rr-new')
            write(out / 'rr_bypass/b1eb5db361c10621.compute.dxil', 400, b'local-poisson-new')
            write(out / 'rr_bypass/b1eb5db361c10621.compute.primary.sha256', 400, b'0' * 64 + b'\n')
            write(out / 'rr_bypass/stale_removed.compute.dxil', 400, b'orphan-local')
            write(out / 'rr_bypass/stale_removed.compute.primary.sha256', 400, b'1' * 64 + b'\n')
            res = run_seed_and_preflight()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual((out / 'rr_bypass/04e36794ef6fdf63.compute.dxil').read_bytes(), b'local-rr-new')
            self.assertEqual(
                (out / 'rr_bypass/b1eb5db361c10621.compute.primary.sha256').read_bytes(),
                b'0' * 64 + b'\n',
            )
            self.assertFalse((out / 'rr_bypass/stale_removed.compute.dxil').exists())
            self.assertFalse((out / 'rr_bypass/stale_removed.compute.primary.sha256').exists())

            # 3. Clean checkout must NOT mark a differing stale local DXIL current.
            subprocess.run(['git', '-C', folder, 'checkout', '--', 'shaders/replace'], check=True)
            write(top_hlsl, 500, b'top')
            write(rr_hlsl, 500, b'rr-v1')
            write(poisson_hlsl, 500, b'poisson-v1')
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertIn('1234567890abcdef.compute.hlsl', res.stderr)
            self.assertEqual((out / 'rr_bypass/04e36794ef6fdf63.compute.dxil').read_bytes(), b'local-rr-new')
            self.assertEqual(int((out / 'rr_bypass/04e36794ef6fdf63.compute.dxil').stat().st_mtime), 400)

            # 4. Clean checkout WITHOUT matching .sources.sha256 must ignore the seed even when seed mtimes are newer.
            (out / '1234567890abcdef.compute.dxil').unlink()
            (out / '1234567890abcdef.compute.2m.dxil').unlink()
            (out / 'rr_bypass/04e36794ef6fdf63.compute.dxil').unlink()
            (out / 'rr_bypass/b1eb5db361c10621.compute.dxil').unlink()
            (out / 'rr_bypass/b1eb5db361c10621.compute.primary.sha256').unlink()
            os.utime(seed / '1234567890abcdef.compute.dxil', (9999, 9999))
            os.utime(seed / '1234567890abcdef.compute.2m.dxil', (9999, 9999))
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertFalse((out / '1234567890abcdef.compute.dxil').exists())
            self.assertFalse((out / '1234567890abcdef.compute.2m.dxil').exists())

            # A mismatched .sources.sha256 (even with newer seed mtimes) must also be rejected without copying.
            (seed / '.sources.sha256').write_text('0' * 64 + '\n')
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertFalse((out / '1234567890abcdef.compute.2m.dxil').exists())
            os.utime(seed / '1234567890abcdef.compute.dxil', (100, 100))
            os.utime(seed / '1234567890abcdef.compute.2m.dxil', (100, 100))

            def write_matching_seed_hash():
                funcs = '\n'.join(
                    re.search(rf'(?ms)^{fn}\(\) \{{.*?^\}}', script).group(0)
                    for fn in ('shader_sources_hash', 'shader_outputs_hash', 'write_shader_manifest')
                )
                hash_cmd = funcs + '\nh="$(shader_sources_hash)"\nwrite_shader_manifest "$SEED_DIR" "$h"\nprintf "%s\\n" "$h"\n'
                return subprocess.run(
                    ['bash', '-euo', 'pipefail', '-c', hash_cmd],
                    env={'HERE': folder, 'SEED_DIR': str(seed), 'PATH': os.environ['PATH']},
                    text=True,
                    capture_output=True,
                    check=True,
                ).stdout.strip()

            # Once .sources.sha256 matches the checkout's sources/sidecars/includes/build.rs, reseeding passes,
            # publishes the matching .sources.sha256 in $SHADER_OUT, prunes deleted top-level outputs, and
            # skips orphan rr_bypass seeds while copying valid primary digest sidecars.
            write(out / 'deadbeefdeadbeef.compute.dxil', 100, b'deleted-primary')
            write(out / 'deadbeefdeadbeef.compute.views', 100, b'0 1 2\n')
            (out / '.sources.sha256').write_text('f' * 64 + '\n')
            h_initial = write_matching_seed_hash()
            res = run_seed_and_preflight()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual((out / '.sources.sha256').read_text().splitlines()[0], h_initial)
            self.assertEqual(len((out / '.sources.sha256').read_text().splitlines()), 2)
            self.assertFalse((out / 'deadbeefdeadbeef.compute.dxil').exists())
            self.assertFalse((out / 'deadbeefdeadbeef.compute.views').exists())
            self.assertEqual((out / '1234567890abcdef.compute.dxil').read_bytes(), b'seed-top')
            self.assertEqual((out / '1234567890abcdef.compute.2m.dxil').read_bytes(), b'seed-top-2m')
            self.assertEqual((out / 'rr_bypass/04e36794ef6fdf63.compute.dxil').read_bytes(), b'seed-rr-old')
            self.assertGreaterEqual((out / 'rr_bypass/04e36794ef6fdf63.compute.dxil').stat().st_mtime, 500)
            self.assertEqual((out / 'rr_bypass/b1eb5db361c10621.compute.dxil').read_bytes(), b'seed-poisson-old')
            self.assertGreaterEqual((out / 'rr_bypass/b1eb5db361c10621.compute.dxil').stat().st_mtime, 500)
            self.assertEqual(
                (out / 'rr_bypass/b1eb5db361c10621.compute.primary.sha256').read_bytes(),
                b'a' * 64 + b'\n',
            )
            self.assertFalse((out / 'rr_bypass/deadbeefdeadbeef.compute.dxil').exists())
            self.assertFalse((out / 'rr_bypass/deadbeefdeadbeef.compute.primary.sha256').exists())

            # A committed include edit invalidates the previous .sources.sha256 (clearing the stale marker in out)
            # so stale seeds fail preflight, and reseeding updates out/.sources.sha256 to the new hash.
            shared_inc = root / 'shaders/shared.hlsli'
            write(shared_inc, 550, b'// new committed include\n')
            subprocess.run(['git', '-C', folder, 'add', 'shaders/shared.hlsli'], check=True)
            subprocess.run(['git', '-C', folder, 'commit', '-q', '-m', 'include'], check=True)
            (out / '1234567890abcdef.compute.dxil').unlink()
            (out / '1234567890abcdef.compute.2m.dxil').unlink()
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertFalse((out / '.sources.sha256').exists())
            self.assertFalse((out / '1234567890abcdef.compute.2m.dxil').exists())
            h_inc = write_matching_seed_hash()
            self.assertNotEqual(h_inc, h_initial)
            res = run_seed_and_preflight()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual((out / '.sources.sha256').read_text().splitlines()[0], h_inc)

            # A committed .views or .interface sidecar edit also invalidates .sources.sha256.
            views_sidecar = sources / '1234567890abcdef.compute.views'
            write(views_sidecar, 560, b'0 1 2\n')
            subprocess.run(['git', '-C', folder, 'add', 'shaders/replace'], check=True)
            subprocess.run(['git', '-C', folder, 'commit', '-q', '-m', 'views'], check=True)
            (out / '1234567890abcdef.compute.dxil').unlink()
            (out / '1234567890abcdef.compute.2m.dxil').unlink()
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertFalse((out / '1234567890abcdef.compute.dxil').exists())
            write_matching_seed_hash()
            res = run_seed_and_preflight()
            self.assertEqual(res.returncode, 0, res.stderr)

            # Editing apps/larp/build.rs invalidates both .sources.sha256 and cached local DXILs.
            build_rs = root / 'apps/larp/build.rs'
            build_rs.parent.mkdir(parents=True, exist_ok=True)
            write(build_rs, 570, b'// flags v1\n')
            subprocess.run(['git', '-C', folder, 'add', 'apps/larp/build.rs'], check=True)
            subprocess.run(['git', '-C', folder, 'commit', '-q', '-m', 'build-rs'], check=True)
            for p in (
                out / '1234567890abcdef.compute.dxil',
                out / '1234567890abcdef.compute.2m.dxil',
                out / 'rr_bypass/04e36794ef6fdf63.compute.dxil',
                out / 'rr_bypass/b1eb5db361c10621.compute.dxil',
            ):
                os.utime(p, (565, 565))
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            write_matching_seed_hash()
            res = run_seed_and_preflight()
            self.assertEqual(res.returncode, 0, res.stderr)

            # Dirty packed source, current primary and missing variant. Unverified seed is ignored.
            pixel = sources / '1234567890abcdef.pixel.hlsl'
            packed = out / '1234567890abcdef.pixel.packed.dxil'
            packed_2m = out / '1234567890abcdef.pixel.packed.2m.dxil'
            write(pixel, 600, b'#ifdef LARP_PACKED_HALVES\n#endif\n')
            os.utime(sources, (600, 600))
            write(out / '1234567890abcdef.pixel.dxil', 800)
            write(out / '1234567890abcdef.pixel.2m.dxil', 800)
            write(seed / packed.name, 9999, b'seed-packed')
            write(seed / packed_2m.name, 9999, b'seed-packed-2m')
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertIn(f'{pixel.name} (packed)', res.stderr)
            self.assertFalse(packed.exists())
            self.assertFalse(packed_2m.exists())
            os.utime(seed / packed.name, (100, 100))
            os.utime(seed / packed_2m.name, (100, 100))

            write(packed, 700, b'local-packed')
            write(packed_2m, 700, b'local-packed-2m')
            res = run_seed_and_preflight()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(packed.read_bytes(), b'local-packed')
            self.assertEqual(packed.stat().st_mtime, 700)
            self.assertEqual(packed_2m.read_bytes(), b'local-packed-2m')
            self.assertEqual(packed_2m.stat().st_mtime, 700)

            # A clean checkout can refresh an identical seed only when .sources.sha256 matches.
            subprocess.run(['git', '-C', folder, 'add', 'shaders/replace'], check=True)
            subprocess.run(['git', '-C', folder, 'commit', '-q', '-m', 'pixel'], check=True)
            write_matching_seed_hash()
            os.utime(sources, (750, 750))
            res = run_seed_and_preflight()
            self.assertNotEqual(res.returncode, 0, res.stderr)
            self.assertIn(f'{pixel.name} (packed)', res.stderr)
            self.assertEqual(packed.read_bytes(), b'local-packed')
            self.assertEqual(packed.stat().st_mtime, 700)
            packed.unlink()
            packed_2m.unlink()
            res = run_seed_and_preflight()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(packed.read_bytes(), b'seed-packed')
            self.assertGreaterEqual(packed.stat().st_mtime, 750)
            self.assertEqual(packed_2m.read_bytes(), b'seed-packed-2m')
            self.assertGreaterEqual(packed_2m.stat().st_mtime, 750)

            # Provenance guard when DXC becomes available at line 1136:
            # First establish a complete 1-to-1 matching seed baseline (including pixel primary DXILs and sidecars)
            # and confirm CAN_CERTIFY_SHADERS=1; then introduce a single differing newer local DXIL and confirm
            # SEED_COMPLETE=0 forces CAN_CERTIFY_SHADERS=0.
            write(seed / '1234567890abcdef.pixel.dxil', 100, b'fixture')
            write(seed / '1234567890abcdef.pixel.2m.dxil', 100, b'fixture')
            write(seed / '1234567890abcdef.compute.views', 100, b'0 1 2\n')
            write_matching_seed_hash()
            fake_dxc_dir = root / 'fake-dxc'
            (fake_dxc_dir / 'bin').mkdir(parents=True)
            fake_dxc = fake_dxc_dir / 'bin/dxc'
            fake_dxc.write_text('#!/bin/sh\nexit 0\n')
            fake_dxc.chmod(0o755)

            def run_with_late_dxc():
                code = """
dxc_usable() { return 0; }
fetch_dxc() { return 1; }
command() {
  if [ "${1:-}" = "-v" ] && [ "${2:-}" = "dxc" ]; then return 1; fi
  builtin command "$@"
}
""" + block + '\nprintf "CAN_CERTIFY=%s\\n" "$CAN_CERTIFY_SHADERS"\n'
                env = {
                    'HERE': folder,
                    'SHADER_OUT': str(out),
                    'SHADER_REPLACE_DIR': str(seed),
                    'DXC_FETCH': '0',
                    'DXC_DIR': str(fake_dxc_dir),
                    'PATH': os.environ['PATH'],
                }
                return subprocess.run(['bash', '-euo', 'pipefail', '-c', code], env=env, text=True, capture_output=True)

            res_base = run_with_late_dxc()
            self.assertEqual(res_base.returncode, 0, res_base.stderr)
            self.assertIn('CAN_CERTIFY=1', res_base.stdout)

            # Establish a certified $SHADER_OUT manifest, confirm repeated runs keep it untouched (no churn),
            # and confirm substituting a modified DXIL invalidates certification (CAN_CERTIFY=0) and removes it.
            write(out / '1234567890abcdef.compute.views', 100, b'0 1 2\n')
            res_cert = run_seed_and_preflight()
            self.assertEqual(res_cert.returncode, 0, res_cert.stderr)
            os.utime(out / '.sources.sha256', (12345, 12345))
            res_unchanged = run_with_late_dxc()
            self.assertEqual(res_unchanged.returncode, 0, res_unchanged.stderr)
            self.assertIn('CAN_CERTIFY=1', res_unchanged.stdout)
            self.assertEqual(int((out / '.sources.sha256').stat().st_mtime), 12345)

            # Direct check of write_shader_manifest (post-Cargo path): idempotent on unchanged dir,
            # hashes symlinked outputs & symlinked rr_bypass dirs, and propagates sha256sum failures.
            manifest_funcs = '\n'.join(
                re.search(rf'(?ms)^{fn}\(\) \{{.*?^\}}', script).group(0)
                for fn in ('shader_sources_hash', 'shader_outputs_hash', 'shader_manifest_valid', 'write_shader_manifest')
            )
            res_post_cargo = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', manifest_funcs + '\nwrite_shader_manifest "$SHADER_OUT" "$(shader_sources_hash)"\n'],
                env={'HERE': folder, 'SHADER_OUT': str(out), 'PATH': os.environ['PATH']},
                text=True,
                capture_output=True,
            )
            self.assertEqual(res_post_cargo.returncode, 0, res_post_cargo.stderr)
            self.assertEqual(res_post_cargo.stderr, '')
            self.assertEqual(int((out / '.sources.sha256').stat().st_mtime), 12345)

            # Symlinked outputs and symlinked rr_bypass directories must be hashed; changing the target invalidates.
            sym_dir = root / 'sym-out'
            sym_dir.mkdir()
            sym_target_dir = root / 'sym-rr-target'
            sym_target_dir.mkdir()
            sym_dxil_target = root / 'sym-dxil-target.dxil'
            sym_dxil_target.write_bytes(b'sym-v1')
            (sym_target_dir / '04e36794ef6fdf63.compute.dxil').write_bytes(b'sym-rr-v1')
            (sym_dir / '1234567890abcdef.compute.dxil').symlink_to(sym_dxil_target)
            (sym_dir / 'rr_bypass').symlink_to(sym_target_dir)
            res_sym = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', manifest_funcs + '\nwrite_shader_manifest "$SYM_DIR" "src-hash"\nshader_manifest_valid "$SYM_DIR" "src-hash"\n'],
                env={'HERE': folder, 'SYM_DIR': str(sym_dir), 'PATH': os.environ['PATH']},
                text=True,
                capture_output=True,
            )
            self.assertEqual(res_sym.returncode, 0, res_sym.stderr)
            (sym_target_dir / '04e36794ef6fdf63.compute.dxil').write_bytes(b'sym-rr-v2')
            res_sym_tamper = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', manifest_funcs + '\nshader_manifest_valid "$SYM_DIR" "src-hash"\n'],
                env={'HERE': folder, 'SYM_DIR': str(sym_dir), 'PATH': os.environ['PATH']},
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(res_sym_tamper.returncode, 0)

            # Dangling managed symlinks (both file and rr_bypass dir) must fail shader_outputs_hash.
            dangling = sym_dir / 'deadbeefdeadbeef.compute.dxil'
            dangling.symlink_to(root / 'does-not-exist.dxil')
            res_dangling = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', manifest_funcs + '\nif shader_outputs_hash "$SYM_DIR" >/dev/null; then exit 0; else exit 1; fi\n'],
                env={'HERE': folder, 'SYM_DIR': str(sym_dir), 'PATH': os.environ['PATH']},
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(res_dangling.returncode, 0, 'dangling managed symlink must fail hashing')
            dangling.unlink()

            dangling_rr_dir = root / 'sym-dangling-rr'
            dangling_rr_dir.mkdir()
            (dangling_rr_dir / '1234567890abcdef.compute.dxil').write_bytes(b'ok')
            (dangling_rr_dir / 'rr_bypass').symlink_to(root / 'missing-rr-target')
            res_dangling_rr = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', manifest_funcs + '\nif shader_outputs_hash "$SYM_DIR" >/dev/null; then exit 0; else exit 1; fi\n'],
                env={'HERE': folder, 'SYM_DIR': str(dangling_rr_dir), 'PATH': os.environ['PATH']},
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(res_dangling_rr.returncode, 0, 'dangling rr_bypass symlink must fail hashing')

            # An intermediate sha256sum failure must NOT be masked by later files, even inside an `if` condition.
            fault_inject = manifest_funcs + """
sha256sum() {
  for a in "$@"; do
    case "$a" in
      *1234567890abcdef.compute.dxil) return 1 ;;
    esac
  done
  command sha256sum "$@"
}
if shader_outputs_hash "$SYM_DIR" >/dev/null; then
  exit 0
else
  exit 1
fi
"""
            res_err = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', fault_inject],
                env={'HERE': folder, 'SYM_DIR': str(sym_dir), 'PATH': os.environ['PATH']},
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(res_err.returncode, 0, 'intermediate sha256sum failure inside if must fail')

            code_fresh = """
dxc_usable() { return 0; }
fetch_dxc() { return 1; }
""" + block + '\nprintf "CAN_CERTIFY=%s\\n" "$CAN_CERTIFY_SHADERS"\n'
            # Valid certified $SHADER_OUT with DXC -> CAN_CERTIFY=1; tampered DXIL -> CAN_CERTIFY=0 + manifest removed.
            res_valid_dxc = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', code_fresh],
                env={
                    'HERE': folder,
                    'SHADER_OUT': str(out),
                    'DXC': str(fake_dxc),
                    'DXC_FETCH': '0',
                    'DXC_DIR': str(fake_dxc_dir),
                    'PATH': os.environ['PATH'],
                },
                text=True,
                capture_output=True,
            )
            self.assertEqual(res_valid_dxc.returncode, 0, res_valid_dxc.stderr)
            self.assertIn('CAN_CERTIFY=1', res_valid_dxc.stdout)

            write(out / '1234567890abcdef.compute.dxil', 900, b'local-tampered')
            res_tampered = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', code_fresh],
                env={
                    'HERE': folder,
                    'SHADER_OUT': str(out),
                    'DXC': str(fake_dxc),
                    'DXC_FETCH': '0',
                    'DXC_DIR': str(fake_dxc_dir),
                    'PATH': os.environ['PATH'],
                },
                text=True,
                capture_output=True,
            )
            self.assertEqual(res_tampered.returncode, 0, res_tampered.stderr)
            self.assertIn('CAN_CERTIFY=0', res_tampered.stdout)
            self.assertFalse((out / '.sources.sha256').exists())

            (out / '.sources.sha256').write_text('f' * 64 + '\n')
            res = run_with_late_dxc()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn('CAN_CERTIFY=0', res.stdout)
            self.assertFalse((out / '.sources.sha256').exists())

            # Clean output dir with pre-existing DXC -> fresh compile -> CAN_CERTIFY=1,
            # while a stray pre-existing .views sidecar without matching manifest -> CAN_CERTIFY=0.
            for p in list(out.glob('*.dxil')) + list(out.glob('*.views')) + list(out.glob('*.interface')) + list((out / 'rr_bypass').glob('*')):
                p.unlink()
            write(out / '1234567890abcdef.compute.views', 900, b'unverified-sidecar\n')
            res_sidecar = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', code_fresh],
                env={
                    'HERE': folder,
                    'SHADER_OUT': str(out),
                    'DXC': str(fake_dxc),
                    'DXC_FETCH': '0',
                    'DXC_DIR': str(fake_dxc_dir),
                    'PATH': os.environ['PATH'],
                },
                text=True,
                capture_output=True,
            )
            self.assertEqual(res_sidecar.returncode, 0, res_sidecar.stderr)
            self.assertIn('CAN_CERTIFY=0', res_sidecar.stdout)
            (out / '1234567890abcdef.compute.views').unlink()
            res_fresh = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', code_fresh],
                env={
                    'HERE': folder,
                    'SHADER_OUT': str(out),
                    'DXC': str(fake_dxc),
                    'DXC_FETCH': '0',
                    'DXC_DIR': str(fake_dxc_dir),
                    'PATH': os.environ['PATH'],
                },
                text=True,
                capture_output=True,
            )
            self.assertEqual(res_fresh.returncode, 0, res_fresh.stderr)
            self.assertIn('CAN_CERTIFY=1', res_fresh.stdout)

    def test_build_rs_primary_digest_provenance_and_dxbc_validation(self):
        (ROOT / 'cache/build-work').mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=ROOT / 'cache/build-work', prefix='build-rs-test-') as folder:
            bin_path = Path(folder) / 'build_rs_tests'
            compile_res = subprocess.run(
                ['rustc', '--edition', '2024', '--test', str(ROOT / 'apps/larp/build.rs'), '-o', str(bin_path)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(compile_res.returncode, 0, compile_res.stderr)
            run_res = subprocess.run([str(bin_path)], capture_output=True, text=True)
            self.assertEqual(run_res.returncode, 0, run_res.stdout + run_res.stderr)

class TargetCpuTests(unittest.TestCase):
    FUNC = re.search(r'(?ms)^validate_target_cpu\(\) \{.*?^\}', (ROOT / 'build.sh').read_text()).group(0)

    def check_cpu(self, value):
        return subprocess.run(
            ['bash', '-euo', 'pipefail', '-c', self.FUNC + '\nvalidate_target_cpu "$1"', '--', value],
            capture_output=True,
            text=True,
        )

    def test_valid_target_cpus_accepted(self):
        for cpu in ('x86-64-v3', 'x86-64-v4', 'znver5', 'native', 'x86_64', 'skylake.avx512'):
            res = self.check_cpu(cpu)
            self.assertEqual(res.returncode, 0, f'{cpu!r} rejected: {res.stderr}')

    def test_invalid_target_cpus_rejected(self):
        for cpu in ('', '-native', '.znver5', 'x86-64-v3", "-C', 'znver5 foo', 'znver5\nfoo', 'znver5;id', 'znver5é'):
            res = self.check_cpu(cpu)
            self.assertNotEqual(res.returncode, 0, f'{cpu!r} unexpectedly accepted')
            self.assertIn('invalid TARGET_CPU', res.stderr)

if __name__=='__main__':unittest.main()
