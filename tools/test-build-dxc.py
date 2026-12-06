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
if __name__=='__main__':unittest.main()
