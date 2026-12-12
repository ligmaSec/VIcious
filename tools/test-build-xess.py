#!/usr/bin/env python3
"""Exercise the XeSS install and deploy helpers without downloading an SDK."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = (ROOT / 'build.sh').read_text()
FILES = ['libxess.dll', 'libxess_fg.dll', 'libxell.dll', 'LICENSE.txt', 'third-party-programs.txt']
PE = b'MZ' + bytes(58) + (64).to_bytes(4, 'little') + b'PE\0\0\x64\x86'


def function(name):
    return re.search(r'(?ms)^' + name + r'\(\) \{.*?^\}', SCRIPT).group(0)


class XeSSTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.sdk = self.root / 'bin/xess'
        self.deploy = self.root / 'other bin/xess'

    def archive(self, bad=None):
        with zipfile.ZipFile(self.root / 'sdk.zip', 'w') as archive:
            for name in FILES:
                dll = name.endswith('.dll')
                data = PE if dll else b'notice'
                archive.writestr(('bin/' if dll else '') + name, b'invalid' if name == bad else data)

    def invoke(self, action, accept=False):
        helpers = '\n'.join(function(name) for name in ['is_pe64', 'extract_zip_member'])
        body = SCRIPT[SCRIPT.index('# Intel XeSS SDK 3.0.2.'):SCRIPT.index('# Fetches the FSR DLLs into')]
        code = helpers + '\n' + body + '''
CLEANUP=()
accept_license() { [ "$1" = xess ] && [ "$4" = XESS_ACCEPT_LICENSE ] && [ "$ANSWER" = 1 ]; }
fetch_archive() { touch "$HERE/fetched"; mkdir -p "$(dirname "$2")"; cp "$HERE/sdk.zip" "$2"; }
''' + action
        return subprocess.run(['bash', '-euo', 'pipefail', '-c', code], capture_output=True, text=True,
                              env={'PATH': os.environ['PATH'], 'HERE': str(self.root),
                                   'ANSWER': str(int(accept)), 'DEST': str(self.deploy)})

    def test_declined_does_not_fetch(self):
        self.assertEqual(self.invoke('fetch_xess 0').returncode, 0)
        self.assertFalse((self.root / 'fetched').exists())

    def test_partial_manual_install_is_preserved(self):
        self.sdk.mkdir(parents=True)
        (self.sdk / 'libxess.dll').write_bytes(PE)
        self.assertEqual(self.invoke('fetch_xess 0', True).returncode, 0)
        self.assertFalse((self.root / 'fetched').exists())
        self.assertNotEqual(self.invoke('copy_xess "$XESS_DIR" "$DEST" 0').returncode, 0)
        self.assertFalse(self.deploy.exists())

    def test_runtime_follows_the_selected_executable(self):
        self.archive()
        self.assertEqual(self.invoke('fetch_xess 0', True).returncode, 0)
        for profile in ('release', 'diag'):
            result = self.invoke(f'REINSTALL=0; DEPLOY_DIR=; OUT_BIN="$HERE/target/{profile}/larp.exe"; deploy_xess')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertCountEqual([p.name for p in (self.root / 'target' / profile / 'xess').iterdir()], FILES)
        result = self.invoke('REINSTALL=0; DEPLOY_DIR="$HERE/out"; OUT_BIN="$HERE/other/larp.exe"; deploy_xess')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertCountEqual([p.name for p in (self.root / 'out/xess').iterdir()], FILES)
        self.assertFalse((self.root / 'other/xess').exists())

    def test_invalid_pe_leaves_previous_files_alone(self):
        self.archive(bad='libxess_fg.dll')
        self.sdk.mkdir(parents=True)
        old = self.sdk / 'libxess.dll'
        old.write_bytes(b'old')
        self.assertNotEqual(self.invoke('fetch_xess 1', True).returncode, 0)
        self.assertEqual(old.read_bytes(), b'old')
        self.assertEqual(list(self.sdk.iterdir()), [old])

    def test_deploy_copies_only_the_runtime_and_notices(self):
        self.archive()
        result = self.invoke('fetch_xess 0', True)
        self.assertEqual(result.returncode, 0, result.stderr)
        (self.sdk / 'unrelated.dll').write_bytes(PE)
        result = self.invoke('copy_xess "$XESS_DIR" "$XESS_DIR" 0; copy_xess "$XESS_DIR" "$DEST" 0')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertCountEqual([p.name for p in self.deploy.iterdir()], FILES)
        for name in FILES:
            self.assertEqual((self.deploy / name).read_bytes(), (self.sdk / name).read_bytes())
        manual = self.deploy / 'libxell.dll'
        manual.write_bytes(b'old')
        self.assertEqual(self.invoke('copy_xess "$XESS_DIR" "$DEST" 0').returncode, 0)
        self.assertEqual(manual.read_bytes(), b'old')


if __name__ == '__main__':
    unittest.main()
