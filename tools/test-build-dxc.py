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
            check(False)
            write(source, 300)
            check(True)
            write(replacement, 400)
            write(root / 'shaders/shared.hlsli', 500)
            check(True)
            write(replacement, 600)
            write(hdr / 'shared.hlsl', 700)
            check(True)
            write(replacement, 800)
            check(False)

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
