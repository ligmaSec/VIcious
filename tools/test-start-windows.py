#!/usr/bin/env python3
"""Verify start-windows.ps1 and start-windows.bat pin parity with build.sh and agility.rs."""

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]
BUILD_SH = (ROOT / "build.sh").read_text(encoding="utf-8")
PS1 = (ROOT / "start-windows.ps1").read_text(encoding="utf-8")
BAT = (ROOT / "start-windows.bat").read_text(encoding="utf-8")
AGILITY_RS = (ROOT / "apps/larp/src/agility.rs").read_text(encoding="utf-8")


def sh_var(name: str) -> str:
    m = re.search(rf'^{name}="\$\{{{name}:-([^}}]+)\}}"', BUILD_SH, re.M)
    if not m:
        m = re.search(rf'^{name}="([^"]+)"', BUILD_SH, re.M)
    assert m, f"{name} not found in build.sh"
    return m.group(1)


class StartWindowsTests(unittest.TestCase):
    def test_pinned_sdk_hashes_match_build_sh(self):
        # Every optional vendor SDK pin in start-windows.ps1 must stay bit-for-bit identical to build.sh.
        for name in (
            "FSR_VERSION",
            "FSR_LOADER_SHA256",
            "FSR_UPSCALER_SHA256",
            "FSR_FRAMEGEN_SHA256",
            "XESS_SHA256",
            "DLSS_VERSION",
            "DLSS_SHA256",
            "DLSS_DLL_SHA256",
            "STREAMLINE_VERSION",
            "STREAMLINE_SHA256",
        ):
            val = sh_var(name)
            self.assertIn(val, PS1, f"{name}={val} missing or mismatched in start-windows.ps1")

    def test_agility_sdk_version_matches_agility_rs(self):
        self.assertIn("1.620.2", AGILITY_RS)
        self.assertIn('$AgilityVersion = "1.620.2"', PS1)
        self.assertIn("70489669c2bbeaf318b62d72b0ac3e753d521387bfc848c9763791c4e920bfcc", PS1)
        self.assertIn("70a6d47d335b4a15180544c01a35b84474522a369dc582d85fe057313a3aeaa0", PS1)
        self.assertIn("3140822f550003d322b0a0681e0c40af7364c561296a1d7eeb96b3258c9cd32d", PS1)

    def test_security_and_license_invariants(self):
        # Never execute untrusted data or auto-download without explicit license gating.
        self.assertNotIn("Invoke-Expression", PS1)
        self.assertNotRegex(PS1, r"\biex\b")
        self.assertIn("Tls12", PS1)
        self.assertIn("Test-Pe64", PS1)
        self.assertIn("Confirm-SdkLicense", PS1)
        self.assertNotIn("[Y/n]", PS1, "all SDK prompts must require explicit y/yes consent")
        self.assertIn("Get-FileHash -LiteralPath", PS1)
        self.assertIn("game-exe.txt", PS1)
        for key in ("agility", "fsr", "xess", "dlss", "streamline"):
            self.assertIn(f'-Key "{key}"', PS1)

    def test_no_case_insensitive_alias_collision_in_param_block(self):
        m = re.search(r"(?ms)^param\s*\((.*?)\n\)", PS1)
        self.assertIsNotNone(m)
        body = m.group(1)
        names = [n.lower() for n in re.findall(r"\$([A-Za-z_][A-Za-z0-9_]*)", body)]
        aliases = [a.lower() for grp in re.findall(r"\[Alias\(([^)]+)\)\]", body) for a in re.findall(r'"([^"]+)"', grp)]
        collisions = set(names) & set(aliases)
        self.assertEqual(collisions, set(), f"PowerShell parameter/alias collision: {collisions}")

    def test_bat_launcher_uses_execution_policy_bypass_and_forwards_args(self):
        self.assertIn("-STA -NoProfile -ExecutionPolicy Bypass -File", BAT)
        self.assertIn("start-windows.ps1", BAT)
        self.assertIn("%*", BAT)

    def test_ps1_braces_are_balanced(self):
        # Basic structural sanity check when pwsh is unavailable on Linux.
        depth = 0
        for ch in PS1:
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                self.assertGreaterEqual(depth, 0, "unmatched closing brace in start-windows.ps1")
        self.assertEqual(depth, 0, "unclosed brace in start-windows.ps1")

    def test_pwsh_help_smoke_when_available(self):
        import shutil
        import subprocess
        pwsh = shutil.which("pwsh")
        if not pwsh:
            self.skipTest("pwsh not installed")
        res = subprocess.run(
            [pwsh, "-NoProfile", "-File", str(ROOT / "start-windows.ps1"), "--help"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("start-windows.bat", res.stdout)


if __name__ == "__main__":
    unittest.main()
