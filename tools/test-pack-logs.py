#!/usr/bin/env python3
"""Tests for ./update.sh --pack-logs: what it collects and that identifiers are replaced (temp folders, fake tools)."""
import os
import shutil
import subprocess
import tarfile
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DELEGATE = "z6Mktgk3MTN39VLnQLE9cNy8kUji8gfwe364xPKrG63n8xRD"
OWN_NODE = "z6MkwnNodeAbcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNP"
OTHER_NODE = "z6MkthrNodeBcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNQ"
STEAM_ID = "76561198012345678"
USER = "alicetester"
HOST = "alices-desktop"


class PackLogsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="larp-pack-test-"))
        self.addCleanup(shutil.rmtree, self.tmp)
        self.home = self.tmp / "home" / USER
        self.home.mkdir(parents=True)
        bin_dir = self.tmp / "bin"
        bin_dir.mkdir()
        fakes = {
            "id": f'#!/bin/sh\n[ "$1" = -un ] && echo {USER} || exec /usr/bin/id "$@"\n',
            "uname": f'#!/bin/sh\nif [ "$1" = -n ]; then echo {HOST}; else echo fake; fi\n',
            "hostname": f"#!/bin/sh\necho {HOST}.example.lan\n",
            "getent": f"#!/bin/sh\necho '{USER}:x:1000:1000:Alice Example,,,:/home/{USER}:/bin/bash'\n",
            "rad": (
                "#!/bin/sh\n"
                'case "$*" in\n'
                f"  'self --did') echo did:key:{OWN_NODE} ;;\n"
                "  'self --alias') echo alicealias ;;\n"
                "  '--version') echo 'rad 1.10.3' ;;\n"
                "  'issue comment --help') echo 'Usage: rad issue comment [OPTIONS] <ISSUE_ID>  -m, --message <MESSAGE>' ;;\n"
                "esac\n"
            ),
            "vulkaninfo": (
                "#!/bin/sh\nprintf 'GPU0:\\n\\tdeviceName = Test GPU\\n\\tdriverInfo = Mesa 26.3.1\\n"
                "\\tdeviceUUID = 11111111-2222-3333-4444-555555555555\\n'\n"
            ),
        }
        for name, text in fakes.items():
            path = bin_dir / name
            path.write_text(text)
            path.chmod(0o755)
        self.env = {
            "PATH": f"{bin_dir}:{os.environ['PATH']}",
            "HOME": str(self.home),
            "USER": USER,
            "LC_ALL": "C.UTF-8",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        # The checkout the script runs from, with a build of its commit.
        self.src = self.tmp / "src"
        self.src.mkdir()
        shutil.copy(ROOT / "update.sh", self.src / "update.sh")
        self.run_git("init", "-q")
        self.run_git("config", "user.name", "Alice Example")
        self.run_git("config", "user.email", "alice@example.org")
        self.run_git("add", "update.sh")
        self.run_git("commit", "-q", "-m", "x")
        head = self.run_git("rev-parse", "HEAD")
        (self.src / "bin").mkdir()
        (self.src / "bin" / "larp.exe").write_bytes(b"MZ\0\0larp-build-stamp:" + head.encode() + b";\0")
        self.logs = self.src / "logs"
        self.logs.mkdir()
        self.title = self.src / "data" / "7952987A"
        (self.title / "temp").mkdir(parents=True)
        self.machine_id = Path("/etc/machine-id").read_text().strip() if Path("/etc/machine-id").is_file() else ""

    def run_git(self, *args):
        return subprocess.run(
            ["git", *args], cwd=self.src, env=self.env, check=True, capture_output=True, text=True
        ).stdout.strip()

    def write_log(self, name, text, age=0):
        path = self.logs / name
        path.write_text(text)
        when = time.time() - age
        os.utime(path, (when, when))
        return path

    def fake_identity(self, user, host, full_name="Alice Example"):
        fakes = {
            "id": f'#!/bin/sh\n[ "$1" = -un ] && echo {user} || exec /usr/bin/id "$@"\n',
            "uname": f'#!/bin/sh\nif [ "$1" = -n ]; then echo {host}; else echo fake; fi\n',
            "hostname": f"#!/bin/sh\necho {host}.example.lan\n",
            "getent": f"#!/bin/sh\necho '{user}:x:1000:1000:{full_name},,,:/home/{user}:/bin/bash'\n",
        }
        for name, text in fakes.items():
            path = self.tmp / "bin" / name
            path.write_text(text)
            path.chmod(0o755)
        self.env["USER"] = user

    def pack(self, *args):
        out = self.tmp / "out"
        result = subprocess.run(
            ["bash", str(self.src / "update.sh"), "--pack-logs", "--out", str(out), *args],
            env=self.env, capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        archives = sorted(out.glob("larp-report-*.tar.gz"))
        self.assertEqual(len(archives), 1, result.stdout)
        with tarfile.open(archives[0]) as tar:
            files = {
                m.name.split("/", 1)[1]: tar.extractfile(m).read().decode()
                for m in tar.getmembers() if m.isfile()
            }
        summary = archives[0].with_suffix("").with_suffix(".txt").read_text()
        return result.stdout, files, summary

    def session(self):
        home = str(self.home)
        win = "Z:" + home.replace("/", "\\")
        return (
            "Launching larp.exe (console=series-x)\n"
            f"[launcher] larp.exe={home}/larp/bin/larp.exe build=abc1234\n"
            f"[launcher] proton={self.tmp}/proton-test\n"
            f"\x1b[2m2026-12-09T21:54:29.501295Z\x1b[0m \x1b[32m INFO\x1b[0m shader replacements: folder={win}\\larp\\bin\n"
            f'00a4:err:ntoskrnl:ZwLoadDriver L"{win.replace(chr(92), chr(92) * 2)}\\\\cache": c00000e5\n'
            f"user {USER} on {HOST} (DNS {HOST}.example.lan), {HOST.upper()} in wine\n"
            f"machine {self.machine_id}\n"
            "net 192.168.1.23 and 192.168.1.23:27015, peer 10.0.0.7, loopback 127.0.0.1, v6 fe80::1c2b:3aff:fe4d:5e6f\n"
            "nic AA:BB:CC:DD:EE:0F, wifi 11-22-33-44-55-66, mail Alice.Ex@mail.example.com.\n"
            f"steam {STEAM_ID}, Serial Number: SN-998877, serial=XYZ123\n"
            f"radicle did:key:{OWN_NODE} alias alicealias other {OTHER_NODE} maintainer {DELEGATE}\n"
            f"name Alice Example\n"
            "keep 21:54:29 1.4.311.0 0x6ffff2449160 2560x1440@60/1 larp_gpu::pipeline 26.3.0 std::fs\n"
            "err:vulkan: device lost\n"
        )

    def test_identifiers_are_replaced_with_stable_placeholders(self):
        steam = self.home / ".steam" / "steam" / "config"
        steam.mkdir(parents=True)
        (steam / "loginusers.vdf").write_text(
            '"users"\n{\n\t"76561198000000001"\n\t{\n\t\t"AccountName"\t\t"alice_steam77"\n'
            '\t\t"PersonaName"\t\t"AliceTheGreat"\n\t}\n}\n'
        )
        self.write_log("play-20261209-215428.log", self.session() + "steam user alice_steam77 aka AliceTheGreat\n")
        (self.src / "options.ini").write_text(f"[launcher]\ngame_dir={self.home}/Games/x\n")
        out, files, summary = self.pack()
        text = "\n".join(files.values()) + summary
        for secret in (USER, HOST, "alices", str(self.home), "192.168.1.23", "10.0.0.7", "fe80::1c2b",
                       "AA:BB:CC", "11-22-33", "Alice.Ex", "mail.example", STEAM_ID, "SN-998877", "XYZ123",
                       OWN_NODE, OTHER_NODE, "alicealias", "Alice Example", "1111111", "alice_steam77", "AliceTheGreat", self.machine_id or USER):
            self.assertNotIn(secret.lower(), text.lower(), secret)
        log = files["logs/play-20261209-215428.log"]
        self.assertNotIn("\x1b[", log)
        self.assertIn("folder=Z:<home>\\larp\\bin", log)
        self.assertIn('L"Z:<home>\\\\cache', log)
        self.assertIn("user <user> on <host> (DNS <host>)", log)
        self.assertIn("<host> in wine", log)
        self.assertIn("net <ip-1> and <ip-1>:27015, peer <ip-2>, loopback 127.0.0.1, v6 <ip-3>", log)
        self.assertIn("nic <mac-1>, wifi <mac-2>, mail <email-1>.", log)
        self.assertIn("steam <steam-id-1>, Serial Number: <id-1>, serial=<id-2>", log)
        self.assertIn(f"radicle did:key:<rad-node> alias <rad-alias> other <rad-node-1> maintainer {DELEGATE}", log)
        self.assertIn("name <name>", log)
        self.assertIn("steam user <steam-account> aka <steam-account>", log)
        self.assertIn("keep 21:54:29 1.4.311.0 0x6ffff2449160 2560x1440@60/1 larp_gpu::pipeline 26.3.0 std::fs", log)
        if self.machine_id:
            self.assertIn("machine <machine-id>", log)
        self.assertIn("game_dir=<home>/Games/x", files["options.ini"])
        # The summary goes through the same mapping.
        self.assertIn("net <ip-1>", summary)
        self.assertIn("device lost", summary)

    def test_system_summary(self):
        self.write_log("play-20261209-215428.log", self.session())
        (self.tmp / "proton-test").mkdir()
        (self.tmp / "proton-test" / "version").write_text("1700000000 proton-9.0-test\n")
        out, files, summary = self.pack()
        system = files["system.txt"]
        self.assertRegex(system, r"source: \S+ at [0-9a-f]{12}\n")
        self.assertIn("larp.exe: a build of", system)
        self.assertIn("deviceName = Test GPU", system)
        self.assertIn("driverInfo = Mesa 26.3.1", system)
        self.assertNotIn("deviceUUID", system)
        self.assertIn("proton: proton-test 1700000000 proton-9.0-test", system)
        self.assertIn("kernel:", system)
        self.assertIn("## System", summary)

    def test_sessions_and_what_is_left_out(self):
        self.write_log("play-20261201-100000.log", "old session\n", age=3 * 86400)
        self.write_log("play-20261208-100000.log", "middle session\n", age=86400)
        self.write_log("play-20261209-100000.log", "newest session\n")
        os.symlink("play-20261209-100000.log", self.logs / "play.log")
        old_crash = self.title / "temp" / "game-20261130-000000-1.crash.log"
        old_crash.write_text("old crash\n")
        os.utime(old_crash, (time.time() - 30 * 86400,) * 2)
        (self.title / "temp" / "game-20261209-100500-1.crash.log").write_text("new crash\n")
        (self.title / "temp" / "0000.dmp").write_bytes(b"MDMP\0")
        (self.title / "temp" / "telemetrycache.dat").write_bytes(b"\0" * 10)
        (self.title / "saves").mkdir()
        (self.title / "saves" / "slot0").write_bytes(b"save")
        (self.title / "crashes.log").write_text("unix time 1, process 1\nfirst\n\nunix time 2, process 2\nsecond crash\n")
        (self.title / "settings.ini").write_text("upscaler=fsr\n")
        out, files, summary = self.pack()
        self.assertEqual(sorted(f for f in files if f.startswith("logs/")), ["logs/play-20261209-100000.log"])
        self.assertIn("crashes/game-20261209-100500-1.crash.log", files)
        self.assertNotIn("crashes/game-20261130-000000-1.crash.log", files)
        self.assertFalse([f for f in files if f.endswith((".dmp", ".dat")) or "save" in f], files)
        self.assertIn("second crash", files["crashes/larp-crashes-7952987A.log"])
        self.assertIn("upscaler=fsr", files["settings-7952987A.ini"])
        self.assertIn("### Latest entry of larp-crashes-7952987A.log\n````text\nunix time 2, process 2\nsecond crash\n````", summary)
        # Default VIcious mode points bug reports to GitHub issues without suggesting rad.
        self.assertIn("https://github.com/ligmaSec/VIcious/issues", out)
        self.assertNotIn("rad issue comment", out)
        self.assertIn("look them over", out)
        # Opt-in Radicle mode (LARP_UPDATE_RID set) still prints Radicle issue guidance.
        shutil.rmtree(self.tmp / "out")
        self.env["LARP_UPDATE_RID"] = "zTestRepo"
        out, files, summary = self.pack()
        self.assertIn("Your rad (rad 1.10.3) cannot attach files", out)
        self.assertIn("rad issue comment ISSUE_ID", out)
        # Another program named rad is not asked who the tester is, and its command is not suggested.
        rad = self.tmp / "bin" / "rad"
        rad.write_text('#!/bin/sh\necho "usage: rad [-dfhv]"\necho did:key:z6MkNotARadicleNode\n')
        shutil.rmtree(self.tmp / "out")
        out, files, summary = self.pack()
        self.assertIn("The Radicle CLI is not installed here", out)
        self.assertNotIn("rad issue comment", out)
        self.assertNotIn("Your rad", out)
        self.env.pop("LARP_UPDATE_RID", None)
        shutil.rmtree(self.tmp / "out")
        out, files, summary = self.pack("--sessions", "2")
        self.assertEqual(
            sorted(f for f in files if f.startswith("logs/")),
            ["logs/play-20261208-100000.log", "logs/play-20261209-100000.log"],
        )

    def test_summary_fits_in_a_comment(self):
        self.write_log("play-20261209-215428.log", "".join(f"[launcher] line {i} " + "x" * 300 + "\n" for i in range(3000)))
        out, files, summary = self.pack()
        self.assertLessEqual(len(summary.encode()), 61000)
        self.assertIn("[cut at", summary)
        # The code block it was cut in is closed.
        self.assertEqual(sum(line.startswith("````") for line in summary.splitlines()) % 2, 0)

    def test_prefixed_and_zoned_addresses_are_replaced(self):
        self.write_log("play-20261209-215428.log", (
            "ip:192.168.1.23 addr:10.0.0.5 mailto:alice@example.com mac:aa:bb:cc:dd:ee:ff\n"
            f"uid:{STEAM_ID} player-{STEAM_ID} steam_id={STEAM_ID}\n"
            "v6 fe80::1c2b:3aff:fe4d:5e6f%eth0 mapped ::ffff:192.168.1.23 host 192.168.1.23-eth0\n"
            "C:/Program Files (x86)/Steam/userdata/123456789/config\n"
            "keep larp_gpu::cache dead::beef deserial: 5 serial=0\n"
        ))
        out, files, summary = self.pack()
        log = files["logs/play-20261209-215428.log"]
        self.assertIn("ip:<ip-1> addr:<ip-2> mailto:<email-1> mac:<mac-1>\n", log)
        self.assertIn("uid:<steam-id-1> player-<steam-id-1> steam_id=<steam-id-1>\n", log)
        self.assertIn("v6 <ip-3>%eth0 mapped ::ffff:<ip-1> host <ip-1>-eth0\n", log)
        self.assertIn("Steam/userdata/<steam-account-id-1>/config", log)
        self.assertIn("keep larp_gpu::cache dead::beef deserial: 5 serial=0\n", log)

    def test_version_numbers_are_kept(self):
        self.write_log("play-20261209-215428.log", (
            "title version 1.0.2.1 dll nvngx_dlss 3.7.10.0 fsr 4.0.2.0 vulkan 1.3.250.0 dlss 3.8.10.0 v2.1.40.77\n"
            "public 5.146.20.77 and 24.5.13.200, server 1.0.2.1, peer 3.8.10.0:3074\n"
        ))
        out, files, summary = self.pack()
        log = files["logs/play-20261209-215428.log"]
        self.assertIn("title version 1.0.2.1 dll nvngx_dlss 3.7.10.0 fsr 4.0.2.0 vulkan 1.3.250.0 dlss 3.8.10.0 v2.1.40.77\n", log)
        self.assertIn("public <ip-1> and <ip-2>, server <ip-3>, peer <ip-4>:3074\n", log)

    def test_user_name_next_to_other_characters(self):
        self.write_log("play-20261209-215428.log", f"/media/{USER}SSD /tmp/{USER}_cache {USER}2 x{USER}\n")
        out, files, summary = self.pack()
        self.assertIn("/media/<user>SSD /tmp/<user>_cache <user>2 x<user>\n", files["logs/play-20261209-215428.log"])

    def test_short_and_common_names(self):
        self.fake_identity("bob", "pc", full_name="B")
        self.write_log("play-20261209-215428.log", (
            "/media/bobSSD /tmp/bob_cache bob2 kebob bobcat\n"
            "target x86_64-pc-windows-msvc on pc\n"
        ))
        out, files, summary = self.pack()
        log = files["logs/play-20261209-215428.log"]
        self.assertIn("/media/<user>SSD /tmp/<user>_cache <user>2 kebob bobcat\n", log)
        self.assertIn("target x86_64-pc-windows-msvc on pc\n", log)
        # The Steam Deck's default user names no one; its home folder is still replaced.
        self.fake_identity("deck", "steamdeck")
        shutil.rmtree(self.tmp / "out")
        self.write_log("play-20261209-215428.log", f"deck mode on steamdeck, game in {self.home}/Games\n")
        out, files, summary = self.pack()
        self.assertIn("deck mode on steamdeck, game in <home>/Games\n", files["logs/play-20261209-215428.log"])

    def test_summary_keeps_placeholders_in_code_blocks(self):
        self.write_log("play-20261209-215428.log", self.session() + "ERROR in *bold* _x_ # not a heading\n````\n")
        out, files, summary = self.pack()
        inside = False
        for line in summary.splitlines():
            if line.startswith("````"):
                inside = not inside
            elif "<" in line or line.startswith("ERROR"):
                self.assertTrue(inside, line)
        self.assertFalse(inside)
        self.assertIn("`` ``", summary)

    def test_long_crash_entry_and_other_folder(self):
        game = self.tmp / "game"
        (game / "logs").mkdir(parents=True)
        (game / "data" / "7952987A").mkdir(parents=True)
        (game / "logs" / "play-20261209-215428.log").write_text("session\n")
        # One entry far longer than a pipe holds.
        (game / "data" / "7952987A" / "crashes.log").write_text(
            "unix time 1\nold\n\nunix time 2\n" + "".join(f"frame {i} " + "x" * 300 + "\n" for i in range(390))
        )
        (game / "data" / "stalls.log").write_text("stall: 250 ms\n")
        out, files, summary = self.pack("--dir", str(game))
        self.assertIn("crashes/stalls.log", files)
        entry = summary.split("### Latest entry of larp-crashes-7952987A.log\n````text\n", 1)[1].split("````", 1)[0]
        self.assertEqual(len(entry.splitlines()), 60)
        self.assertTrue(entry.startswith("unix time 2\nframe 0 "), entry[:40])

    def test_sessions_must_be_a_number(self):
        self.write_log("play-20261209-215428.log", "x\n")
        for value in ("0", "00", "x"):
            result = subprocess.run(
                ["bash", str(self.src / "update.sh"), "--pack-logs", "--sessions", value], env=self.env, capture_output=True,
                text=True, timeout=60, stdin=subprocess.DEVNULL,
            )
            self.assertEqual(result.returncode, 1, value)
            self.assertIn("a number of 1 or more", result.stderr)

    def test_options_that_do_not_go_together(self):
        for args in (["--pack-logs", "--check"], ["--pack-logs", "--switch", "main"], ["--sessions", "2"]):
            result = subprocess.run(
                ["bash", str(self.src / "update.sh"), *args], env=self.env, capture_output=True, text=True,
                timeout=60, stdin=subprocess.DEVNULL,
            )
            self.assertEqual(result.returncode, 1, args)
            self.assertIn("go", result.stderr)

    def test_no_logs_is_an_error(self):
        result = subprocess.run(
            ["bash", str(self.src / "update.sh"), "--pack-logs"], env=self.env, capture_output=True, text=True, timeout=60,
            stdin=subprocess.DEVNULL,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("no play logs", result.stderr)


if __name__ == "__main__":
    unittest.main()
