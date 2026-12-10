#!/usr/bin/env python3
"""Tests for update.sh's freshness checks (temp git repos, a fake rad, no network)."""
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RID = "zTestRepo"
NID = "z6MkTestDelegate"

FETCHED = "Fetching rad:{rid} from the network, found 5 potential seed(s).\n✓ Target met: {n} seed(s)\n" + "".join(
    f"🌱 Fetched from z6MkSeed{i}\n" for i in range(3)
)
TARGET_ERROR = (
    "Fetching rad:{rid} from the network, found 5 potential seed(s).\n"
    "✗ Target not met: required 3 more seed(s)\n"
    "✗ Error: Fetched from 0 preferred seed(s), could not reach 3 seed(s)\n"
    "✗ Error: Could not replicate from 0 preferred seed(s)\n"
)
PARTIAL = (
    "Fetching rad:{rid} from the network, found 5 potential seed(s).\n"
    "✗ Target not met: required 2 more seed(s)\n"
    "✗ Error: Fetched from 1 preferred seed(s), could not reach 3 seed(s)\n"
    "Successfully fetched from the following seeds:\n"
    "🌱 Fetched from z6MkSeed0\n"
)
CANCELED = (
    "Fetching rad:{rid} from the network, found 5 potential seed(s).\n"
    "✗ 0 of 0 preferred seeds, and 0 of at least 3 total seeds… [dial z6MkSeed0] <canceled>\n"
)


class UpdateTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="larp-update-test-"))
        self.addCleanup(shutil.rmtree, self.tmp)
        self.env = {
            "PATH": f"{self.tmp / 'bin'}:{os.environ['PATH']}",
            "HOME": str(self.tmp / "home"),
            "RAD_HOME": str(self.tmp / "radhome"),
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@example.invalid",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@example.invalid",
            "LARP_UPDATE_RID": RID,
            "LARP_UPDATE_NID": NID,
            "LARP_UPDATE_URL": str(self.tmp / "mirror.git"),
            "FAKE_RAD_OUT": str(self.tmp / "rad-out"),
            "FAKE_LOG": str(self.tmp / "calls"),
            "LC_ALL": "C.UTF-8",
        }
        (self.tmp / "home").mkdir()
        (self.tmp / "radhome").mkdir()
        bin_dir = self.tmp / "bin"
        bin_dir.mkdir()
        self.write_exec(
            bin_dir / "rad", '#!/bin/sh\necho "rad $*" >> "$FAKE_LOG"\ncat "$FAKE_RAD_OUT"\nexit "${FAKE_RAD_EXIT:-0}"\n'
        )
        # Records the limit and runs the command; a real time-out is simulated by the fake rad's exit code.
        self.write_exec(bin_dir / "timeout", '#!/bin/sh\necho "timeout $*" >> "$FAKE_LOG"\nshift 3\nexec "$@"\n')
        # Any rad:// URL the test did not redirect must fail instead of reaching a real node.
        self.write_exec(bin_dir / "git-remote-rad", "#!/bin/sh\necho 'unexpected rad:// fetch' >&2\nexit 1\n")
        self.set_rad(FETCHED)

        for name in ("canonical", "delegate", "mirror"):
            self.git("init", "-q", "--bare", str(self.tmp / f"{name}.git"))
        dev = self.tmp / "dev"
        self.init(dev)
        self.commits = {}
        for name in "ABC":
            (dev / "file").write_text(name)
            self.git("add", "file", cwd=dev)
            self.git("commit", "-q", "-m", name, cwd=dev)
            self.commits[name] = self.git("rev-parse", "HEAD", cwd=dev)
        self.dev = dev

        self.checkout = self.tmp / "checkout"
        self.init(self.checkout)
        self.git("fetch", "-q", str(dev), "main", cwd=self.checkout)
        self.git("reset", "-q", "--hard", self.commits["A"], cwd=self.checkout)
        self.prepare_checkout()

    def init(self, path):
        # git init -b needs git 2.28.
        self.git("init", "-q", str(path))
        self.git("symbolic-ref", "HEAD", "refs/heads/main", cwd=path)

    def prepare_checkout(self):
        self.git("config", f"url.{self.tmp / 'canonical.git'}.insteadOf", f"rad://{RID}", cwd=self.checkout)
        self.git("config", f"url.{self.tmp / 'delegate.git'}.insteadOf", f"rad://{RID}/{NID}", cwd=self.checkout)
        shutil.copy(ROOT / "update.sh", self.checkout / "update.sh")

    def write_exec(self, path, text):
        path.write_text(text)
        path.chmod(0o755)

    def git(self, *args, cwd=None):
        return subprocess.run(
            ["git", *args], cwd=cwd, env=self.env, check=True, capture_output=True, text=True
        ).stdout.strip()

    def set_rad(self, text, code=0):
        (self.tmp / "rad-out").write_text(text.format(rid=RID, n=3))
        self.env["FAKE_RAD_EXIT"] = str(code)

    def publish(self, repo, commit, ref="refs/heads/main"):
        self.git("push", "-q", "-f", str(self.tmp / f"{repo}.git"), f"{self.commits[commit]}:{ref}", cwd=self.dev)

    def run_update(self, *args):
        result = subprocess.run(
            ["bash", "./update.sh", *args], cwd=self.checkout, env=self.env, capture_output=True, text=True, timeout=60,
            stdin=subprocess.DEVNULL,
        )
        return result.returncode, result.stdout + result.stderr

    def head(self):
        return self.git("rev-parse", "HEAD", cwd=self.checkout)

    def test_up_to_date(self):
        self.publish("canonical", "A")
        self.publish("mirror", "A")
        # ls-remote patterns also match namespaced refs; only the exact ref may count.
        self.publish("mirror", "C", f"refs/namespaces/{NID}/refs/heads/main")
        code, out = self.run_update("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("Up to date (main at", out)
        self.assertIn("Radicle, 3 seed(s)", out)

    def test_sync_asks_three_seeds_within_a_time_limit(self):
        self.publish("canonical", "A")
        self.run_update("--check")
        calls = (self.tmp / "calls").read_text()
        self.assertIn(f"timeout -k 5 45 rad sync --fetch --replicas 3 rad:{RID}", calls)

    def test_mirror_behind_radicle_is_fine(self):
        self.publish("canonical", "B")
        self.publish("mirror", "A")
        self.git("merge", "-q", "--ff-only", self.commits["B"], cwd=self.checkout)
        code, out = self.run_update("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("Up to date", out)

    def test_stale_seed_with_newer_mirror_is_not_up_to_date(self):
        self.publish("canonical", "A")
        self.publish("mirror", "B")
        self.assert_not_confirmed()
        # A commit the checkout has never seen.
        (self.dev / "file").write_text("D")
        self.git("commit", "-q", "-am", "D", cwd=self.dev)
        self.commits["D"] = self.git("rev-parse", "HEAD", cwd=self.dev)
        self.publish("mirror", "D")
        self.assert_not_confirmed()

    def assert_not_confirmed(self):
        for args in (("--check",), ("--no-build",)):
            code, out = self.run_update(*args)
            self.assertEqual(code, 1, out)
            self.assertIn("could not confirm", out)
            self.assertNotIn("Up to date", out)
        self.assertEqual(self.head(), self.commits["A"])

    def test_update_from_radicle_warns_when_mirror_is_newer(self):
        self.publish("canonical", "B")
        self.publish("mirror", "C")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn("warning:", out)
        self.assertEqual(self.head(), self.commits["B"])

    def test_no_seed_answered_falls_back_to_mirror(self):
        self.set_rad(TARGET_ERROR)
        self.publish("canonical", "A")
        self.publish("mirror", "B")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn("No Radicle seed answered", out)
        self.assertIn("not signature-checked", out)
        self.assertEqual(self.head(), self.commits["B"])

    def test_timed_out_sync_falls_back_to_mirror(self):
        self.set_rad(CANCELED, 124)
        self.publish("canonical", "A")
        self.publish("mirror", "B")
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        self.assertIn("No Radicle seed answered", out)

    def test_sync_cut_short_still_uses_newer_radicle_storage(self):
        # The seed lines are printed only when rad sync finishes, but storage may already hold B.
        self.set_rad(CANCELED, 124)
        self.publish("canonical", "B")
        self.publish("mirror", "A")
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        self.assertIn("Update on Radicle storage, newer than", out)

    def test_shallow_clone_still_compares_with_the_mirror(self):
        self.publish("mirror", "A")
        shutil.rmtree(self.checkout)
        self.git("clone", "-q", "--depth", "1", "-b", "main", f"file://{self.tmp / 'mirror.git'}", str(self.checkout))
        self.prepare_checkout()
        self.publish("canonical", "A")
        self.publish("mirror", "B")
        code, out = self.run_update("--check")
        self.assertEqual(code, 1, out)
        self.assertIn("could not confirm", out)
        self.assertNotIn("Up to date", out)

    def test_sync_cut_short_with_mirror_down_updates_from_radicle_storage(self):
        self.set_rad(CANCELED, 124)
        self.publish("canonical", "B")
        shutil.rmtree(self.tmp / "mirror.git")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn("newer commits may exist", out)
        self.assertEqual(self.head(), self.commits["B"])
        code, out = self.run_update("--check")
        self.assertEqual(code, 1, out)
        self.assertIn("could not check for updates", out)
        self.assertNotIn("Up to date", out)

    def test_mirror_down_after_radicle_check_is_fine(self):
        self.publish("canonical", "A")
        shutil.rmtree(self.tmp / "mirror.git")
        code, out = self.run_update("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("Up to date", out)

    def test_partial_sync_counts_as_checked(self):
        self.set_rad(PARTIAL)
        self.publish("canonical", "B")
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        self.assertIn("Update on Radicle, 1 seed(s)", out)

    def test_nothing_reachable_is_an_error(self):
        self.set_rad(TARGET_ERROR)
        self.publish("canonical", "A")
        shutil.rmtree(self.tmp / "mirror.git")
        code, out = self.run_update("--check")
        self.assertEqual(code, 1, out)
        self.assertIn("could not check for updates", out)
        self.assertNotIn("Up to date", out)

    def test_local_commits_are_reported_as_ahead(self):
        self.publish("canonical", "A")
        self.publish("mirror", "A")
        self.git("merge", "-q", "--ff-only", self.commits["C"], cwd=self.checkout)
        code, out = self.run_update("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("2 commit(s) ahead of the published", out)
        self.assertNotIn("Up to date", out)

    def test_diverged_branch_is_an_error(self):
        (self.checkout / "other").write_text("x")
        self.git("add", "other", cwd=self.checkout)
        self.git("commit", "-q", "-m", "local", cwd=self.checkout)
        self.publish("canonical", "B")
        code, out = self.run_update("--check")
        self.assertEqual(code, 1, out)
        self.assertIn("diverged", out)

    def test_test_branch_uses_delegate_namespace_and_its_mirror_ref(self):
        self.git("checkout", "-q", "-b", "test", cwd=self.checkout)
        self.publish("canonical", "C")
        self.publish("delegate", "B", "refs/heads/test")
        self.publish("mirror", "C", f"refs/namespaces/{NID}/refs/heads/test")
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        self.assertIn("warning:", out)
        self.publish("mirror", "B", f"refs/namespaces/{NID}/refs/heads/test")
        self.publish("mirror", "C")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertEqual(self.head(), self.commits["B"])
        self.assertNotIn("warning:", out)


if __name__ == "__main__":
    unittest.main()
