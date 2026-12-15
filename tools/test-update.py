#!/usr/bin/env python3
"""Tests for update.sh's freshness checks, branch switching and terminal output (temp git repos, a fake rad,
no network)."""
import fcntl
import os
import pty
import re
import select
import shutil
import struct
import subprocess
import tempfile
import termios
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RID = "zTestRepo"
NID = "z6MkTestDelegate"
RAD_VERSION = "rad 1.10.3 (0000000)"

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


class Harness(unittest.TestCase):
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
            bin_dir / "rad",
            "#!/bin/sh\n"
            f'[ "$1" != --version ] || {{ echo "{RAD_VERSION}"; exit 0; }}\n'
            'echo "rad $*" >> "$FAKE_LOG"\ncat "$FAKE_RAD_OUT"\nexit "${FAKE_RAD_EXIT:-0}"\n',
        )
        # Records the limit and runs the command; a real time-out is simulated by the fake rad's exit code.
        self.write_exec(bin_dir / "timeout", '#!/bin/sh\necho "timeout $*" >> "$FAKE_LOG"\nshift 3\nexec "$@"\n')
        # Any rad:// URL the test did not redirect must fail instead of reaching a real node.
        self.write_exec(bin_dir / "git-remote-rad", "#!/bin/sh\necho 'unexpected rad:// fetch' >&2\nexit 1\n")
        # Testers may have git older than 2.23, which has no switch or restore.
        self.write_exec(
            bin_dir / "git",
            "#!/bin/sh\n"
            'case "$1" in switch|restore) echo "git: \'$1\' is not a git command." >&2; exit 1 ;; esac\n'
            f'exec {shutil.which("git")} "$@"\n',
        )
        self.set_rad(FETCHED)

        for name in ("canonical", "delegate", "mirror"):
            self.git("init", "-q", "--bare", str(self.tmp / f"{name}.git"))
        dev = self.tmp / "dev"
        self.init(dev)
        # Tests fetch commits by id from here; git before 2.27 only serves ref tips by default.
        self.git("config", "uploadpack.allowAnySHA1InWant", "true", cwd=dev)
        self.commits = {}
        # update.sh is tracked, as in the repository, so main can carry a different branch list.
        shutil.copy(ROOT / "update.sh", dev / "update.sh")
        for name in "ABC":
            (dev / "file").write_text(name)
            self.git("add", "file", "update.sh", cwd=dev)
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


class UpdateTest(Harness):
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

    def test_another_program_named_rad_is_not_run_as_radicle(self):
        # It prints its usage whatever it is asked, as a router advertisement daemon of that name does.
        self.write_exec(
            self.tmp / "bin" / "rad",
            '#!/bin/sh\necho "rad $*" >> "$FAKE_LOG"\necho "usage: rad [-dfhv]"\necho "Written by someone else"\nexit 1\n',
        )
        self.publish("canonical", "A")
        self.publish("mirror", "B")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn(f"{self.tmp / 'bin' / 'rad'} does not answer as the Radicle CLI", out)
        self.assertNotIn("Written by", out)
        self.assertNotIn("No Radicle seed answered", out)
        self.assertIn("not signature-checked", out)
        self.assertEqual(self.head(), self.commits["B"])
        self.assertNotIn("rad sync", (self.tmp / "calls").read_text())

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
        self.assertIn("1 new commit on main", out)
        self.assertIn("checked on Radicle storage, newer than", out)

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
        self.assertIn("checked on Radicle, 1 seed(s)", out)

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


def script(registry, crlf=False):
    """update.sh with its branch list replaced by registry, or with no list when registry is None."""
    text = (ROOT / "update.sh").read_text()
    start = text.index(": <<'BRANCH_LIST'\n")
    end = text.index("\nBRANCH_LIST\n", start) + len("\nBRANCH_LIST\n")
    if registry is None:
        return text[:start] + text[end:]
    eol = "\r\n" if crlf else "\n"
    return text[:start] + ": <<'BRANCH_LIST'" + eol + registry + "BRANCH_LIST" + eol + text[end:]


REGISTRY = """# name | status | issue | description
main | stable | | The released version.
fix/test-x | active | 1234567 | Tests X | with a bar in it.
old-branch | retired | | Merged into main (abc1234).
experimental | unpublished | | Not published yet, maybe never.
fix/dup | active | | One dup.
feat/dup | active | | Another dup.
"""

FAKE_BUILD = """#!/bin/sh
echo "build $*" >> "$FAKE_LOG"
mkdir -p target/x86_64-pc-windows-msvc/release
printf 'larp-build-stamp:%s;' "$(git rev-parse HEAD)" > target/x86_64-pc-windows-msvc/release/larp.exe
"""


class BranchHarness(Harness):
    """A published main that carries a branch list, and test branches beside it."""

    def setUp(self):
        super().setUp()
        # Main gains the branch list after A; the checkout stays at A, which has none.
        self.commits["R"] = self.commit("C", {"update.sh": script(REGISTRY)})
        # Test branches start from the old main A, so they have no branch list either.
        self.commits["T1"] = self.commit("A", {"crates/larp-shader/src/lib.rs": "one", "build.sh": FAKE_BUILD})
        self.commits["T2"] = self.commit("A", {"crates/larp-shader/src/lib.rs": "two", "build.sh": FAKE_BUILD})
        self.commits["O"] = self.commit("A", {"old": "x"})
        self.publish_all("main", "R")
        self.publish_all("fix/test-x", "T1")
        self.publish_all("old-branch", "O")
        (self.checkout / ".git" / "info" / "exclude").write_text("/target/\n")

    def commit(self, parent, files):
        self.git("checkout", "-q", "--detach", self.commits[parent], cwd=self.dev)
        for name, text in files.items():
            path = self.dev / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
            if name.endswith(".sh"):
                path.chmod(0o755)
        self.git("add", "-A", cwd=self.dev)
        self.git("commit", "-q", "-m", f"on {parent}: {', '.join(files)}", cwd=self.dev)
        return self.git("rev-parse", "HEAD", cwd=self.dev)

    def publish_all(self, branch, commit):
        """Publishes like the maintainer: main canonically, test branches in the delegate's namespace."""
        if branch == "main":
            self.publish("canonical", commit)
            self.publish("mirror", commit)
        else:
            self.publish("delegate", commit, f"refs/heads/{branch}")
            self.publish("mirror", commit, f"refs/namespaces/{NID}/refs/heads/{branch}")

    def current(self):
        return self.git("symbolic-ref", "--short", "HEAD", cwd=self.checkout)

    def switch(self, name, *args):
        return self.run_update("--switch", name, "--no-build", *args)


class BranchTest(BranchHarness):
    """Switching between main and test branches, with the list read from the published main."""

    def test_switch_to_test_branch_and_back(self):
        code, out = self.switch("test-x")
        self.assertEqual(code, 0, out)
        self.assertEqual((self.current(), self.head()), ("fix/test-x", self.commits["T1"]))
        self.assertIn("Switched to fix/test-x at", out)
        self.assertIn("To go back: ./update.sh --switch main", out)
        code, out = self.switch("main")
        self.assertEqual(code, 0, out)
        self.assertEqual((self.current(), self.head()), ("main", self.commits["R"]))
        self.assertNotIn("To go back", out)
        # Back on the test branch, then a plain update says which branch it is on.
        self.switch("/test-x")
        self.assertEqual(self.current(), "fix/test-x")
        code, out = self.run_update("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("On the test branch fix/test-x: Tests X | with a bar in it.", out)
        self.assertIn("Up to date (fix/test-x at", out)

    def test_plain_update_of_test_branch_fast_forwards(self):
        self.switch("test-x")
        self.commits["T1b"] = self.commit("T1", {"more": "y"})
        self.publish_all("fix/test-x", "T1b")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertEqual(self.head(), self.commits["T1b"])
        self.assertIn("Updated fix/test-x", out)

    def test_switch_builds_only_when_needed(self):
        code, out = self.run_update("--switch", "test-x")
        self.assertEqual(code, 0, out)
        self.assertIn("Built", out)
        code, out = self.run_update()
        self.assertEqual(code, 0, out)
        self.assertIn("is already a build of", out)
        self.assertEqual((self.tmp / "calls").read_text().count("build "), 1)

    def test_list_comes_from_the_published_main(self):
        self.switch("test-x")
        # The branch list in the published main changes while the checkout sits on the test branch.
        self.commits["R2"] = self.commit("R", {"update.sh": script(REGISTRY.replace("Tests X", "Now tests Y"))})
        self.publish_all("main", "R2")
        code, out = self.run_update("--list-branches")
        self.assertEqual(code, 0, out)
        self.assertIn("Now tests Y", out)
        self.assertRegex(out, r"fix/test-x +test +all cards +issue 1234567 - you are here\n")
        self.assertIn("Not published yet", out)
        self.assertLess(out.index("Not published yet"), out.index("Retired"))
        self.assertLess(out.index("Retired"), out.index("old-branch"))
        self.assertEqual(self.head(), self.commits["T1"])

    def test_no_branch_list_on_main(self):
        self.commits["N"] = self.commit("C", {"update.sh": script(None)})
        self.publish_all("main", "N")
        code, out = self.switch("test-x")
        self.assertEqual(code, 1, out)
        self.assertIn("the branch list is not published yet", out)
        self.assertEqual(self.current(), "main")

    def test_retired_branch_is_refused(self):
        code, out = self.switch("old-branch")
        self.assertEqual(code, 1, out)
        self.assertIn("old-branch is retired: Merged into main (abc1234).", out)
        self.assertEqual((self.current(), self.head()), ("main", self.commits["A"]))

    def test_checkout_on_retired_branch_is_told(self):
        self.git("fetch", "-q", str(self.dev), self.commits["O"], cwd=self.checkout)
        self.git("checkout", "-q", "-b", "old-branch", self.commits["O"], cwd=self.checkout)
        code, out = self.run_update("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("note: old-branch is retired: Merged into main", out)
        self.assertIn("./update.sh --switch main", out)

    def test_unpublished_branch_is_refused(self):
        code, out = self.switch("experimental")
        self.assertEqual(code, 1, out)
        self.assertIn("experimental is not available yet", out)
        self.assertEqual(self.current(), "main")

    def test_unknown_and_ambiguous_names(self):
        code, out = self.switch("nope")
        self.assertEqual(code, 1, out)
        self.assertIn("there is no branch 'nope'", out)
        code, out = self.switch("dup")
        self.assertEqual(code, 1, out)
        self.assertIn("give the full name", out)
        code, out = self.switch("feat/dup")
        self.assertNotIn("give the full name", out)

    def test_dirty_checkout_is_refused(self):
        (self.checkout / "file").write_text("mine")
        code, out = self.switch("test-x")
        self.assertEqual(code, 1, out)
        self.assertIn("changes of yours", out)
        self.assertIn(" M file", out)
        self.assertIn("git checkout -- FILE", out)
        self.assertEqual((self.current(), (self.checkout / "file").read_text()), ("main", "mine"))
        self.assertNotIn("stash@", self.git("stash", "list", cwd=self.checkout))

    def test_deleted_files_do_not_stop_a_switch(self):
        (self.checkout / "file").unlink()
        code, out = self.switch("test-x")
        self.assertEqual(code, 0, out)
        self.assertNotIn("changes of yours", out)
        self.assertIn("Missing from this folder: file", out)
        self.assertIn("git checkout -- FILE", out)
        self.assertEqual(self.current(), "fix/test-x")
        # Deleted with git rm, the deletion is staged, which is a change the switch would carry over.
        self.git("rm", "-q", "--cached", "-f", "file", cwd=self.checkout)
        (self.checkout / "file").unlink(missing_ok=True)
        code, out = self.switch("main")
        self.assertEqual(code, 1, out)
        self.assertIn("D  file", out)
        self.assertEqual(self.current(), "fix/test-x")

    def test_a_git_that_cannot_list_changes_stops_the_switch(self):
        (self.checkout / "file").write_text("mine")
        self.write_exec(
            self.tmp / "bin" / "git",
            f'#!/bin/sh\ncase "$1" in status) echo "fatal: cannot" >&2; exit 128 ;; esac\nexec {shutil.which("git")} "$@"\n',
        )
        code, out = self.switch("test-x")
        self.assertEqual(code, 1, out)
        self.assertIn("git status failed", out)
        self.assertEqual((self.current(), (self.checkout / "file").read_text()), ("main", "mine"))

    def test_rewritten_test_branch_is_reset_with_deleted_files(self):
        self.switch("test-x")
        (self.checkout / "file").unlink()
        self.publish_all("fix/test-x", "T2")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertEqual((self.current(), self.head()), ("fix/test-x", self.commits["T2"]))

    def test_rewritten_test_branch_is_reset(self):
        self.switch("test-x")
        self.publish_all("fix/test-x", "T2")
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        self.assertEqual(self.head(), self.commits["T1"])
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn("The maintainer rewrote fix/test-x", out)
        self.assertEqual((self.current(), self.head()), ("fix/test-x", self.commits["T2"]))

    def test_rewritten_test_branch_keeps_local_commits(self):
        self.switch("test-x")
        (self.checkout / "mine").write_text("mine")
        self.git("add", "mine", cwd=self.checkout)
        self.git("commit", "-q", "-m", "mine", cwd=self.checkout)
        mine = self.head()
        self.publish_all("fix/test-x", "T2")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertIn("has 1 commit(s) of its own", out)
        self.assertEqual(self.head(), mine)

    def test_rewritten_test_branch_keeps_uncommitted_changes(self):
        self.switch("test-x")
        (self.checkout / "file").write_text("mine")
        self.publish_all("fix/test-x", "T2")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertIn("changes of yours", out)
        self.assertEqual((self.head(), (self.checkout / "file").read_text()), (self.commits["T1"], "mine"))

    def test_rewritten_branch_update_sh_did_not_make_is_kept(self):
        # Made by hand, so update.sh cannot tell the maintainer's old commits from the tester's.
        self.git("fetch", "-q", str(self.dev), self.commits["T1"], cwd=self.checkout)
        self.git("checkout", "-q", "-b", "fix/test-x", self.commits["T1"], cwd=self.checkout)
        self.publish_all("fix/test-x", "T2")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertIn("of its own", out)
        self.assertEqual(self.head(), self.commits["T1"])

    def test_diverged_main_is_never_reset(self):
        self.switch("main")
        self.publish_all("main", "B")
        self.commits["M"] = self.commit("B", {"update.sh": script(REGISTRY), "m": "1"})
        self.publish_all("main", "M")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertIn("diverged", out)
        self.assertEqual(self.head(), self.commits["R"])

    def test_cache_note_only_when_the_translator_differs(self):
        code, out = self.switch("test-x")
        self.assertIn("translates shaders differently", out)
        self.commits["T3"] = self.commit("T1", {"docs.md": "x"})
        self.publish_all("fix/dup", "T3")
        code, out = self.switch("fix/dup")
        self.assertEqual(code, 0, out)
        self.assertNotIn("translates shaders differently", out)

    def test_old_update_sh_on_target_gets_a_way_back(self):
        # The target branch's own update.sh replaces the checkout's copy.
        self.commits["T4"] = self.commit("A", {"update.sh": "#!/bin/sh\necho old\n"})
        self.publish_all("fix/dup", "T4")
        code, out = self.run_update("--switch", "fix/dup", "--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn("To go back: git checkout main && ./update.sh", out)

    def test_registry_lines_are_trimmed_and_bad_ones_named(self):
        registry = (
            "# a comment\r\n"
            "   # an indented comment\r\n"
            "\r\n"
            "   \t \r\n"
            "main | stable | | The released version.\r\n"
            "  fix/test-x |active| 1234567 |  Tests X.  \r\n"
            "a line with no bars\r\n"
            "fix/odd | aktive | | A typo in the status.\r\n"
            "bad name | active | | Spaces in the name.\r\n"
            "fix/short | active\r\n"
        )
        text = script(registry, crlf=True)
        self.commits["R2"] = self.commit("R", {"update.sh": text})
        self.publish_all("main", "R2")
        lines = text.split("\n")
        line = {name: lines.index(next(x for x in lines if x.startswith(name))) + 1
                for name in ("a line with no bars", "fix/odd", "bad name")}
        code, out = self.run_update("--list-branches")
        self.assertEqual(code, 0, out)
        self.assertNotIn("\r", out)
        listed = re.findall(r"^  (\S+) {2,}\S", out, re.M)
        self.assertEqual(listed, ["main", "fix/test-x", "fix/short"], out)
        self.assertIn("Tests X.\n", out)
        self.assertIn(f"leaves out update.sh line {line['a line with no bars']}: it does not start", out)
        self.assertIn(f"leaves out update.sh line {line['fix/odd']} (fix/odd): its status 'aktive'", out)
        self.assertIn(f"leaves out update.sh line {line['bad name']}: it does not start", out)
        code, out = self.switch("test-x")
        self.assertEqual(code, 0, out)
        self.assertEqual((self.current(), self.head()), ("fix/test-x", self.commits["T1"]))

    def test_refused_update_of_existing_branch_stays_on_the_old_one(self):
        self.switch("test-x")
        (self.checkout / "mine").write_text("mine")
        self.git("add", "mine", cwd=self.checkout)
        self.git("commit", "-q", "-m", "mine", cwd=self.checkout)
        mine = self.head()
        self.switch("main")
        self.publish_all("fix/test-x", "T2")
        code, out = self.switch("test-x")
        self.assertEqual(code, 1, out)
        self.assertIn("has 1 commit(s) of its own", out)
        self.assertIn("you are still on main", out)
        self.assertIn("git branch my-test-x fix/test-x && git branch -f fix/test-x", out)
        self.assertEqual((self.current(), self.head()), ("main", self.commits["R"]))
        self.assertEqual(self.git("rev-parse", "fix/test-x", cwd=self.checkout), mine)

    def test_existing_branch_is_updated_in_one_step(self):
        self.switch("test-x")
        self.switch("main")
        self.commits["T1b"] = self.commit("T1", {"more": "y"})
        self.publish_all("fix/test-x", "T1b")
        # An untracked file in the way stops the switch before anything moves.
        (self.checkout / "more").write_text("mine")
        code, out = self.switch("test-x")
        self.assertEqual(code, 1, out)
        self.assertIn("you are still on main", out)
        self.assertEqual((self.current(), self.head()), ("main", self.commits["R"]))
        self.assertEqual(self.git("rev-parse", "fix/test-x", cwd=self.checkout), self.commits["T1"])
        (self.checkout / "more").unlink()
        code, out = self.switch("test-x")
        self.assertEqual(code, 0, out)
        self.assertIn("Switched to fix/test-x and updated it to", out)
        self.assertEqual((self.current(), self.head()), ("fix/test-x", self.commits["T1b"]))

    def test_test_branch_moved_back_is_followed(self):
        self.commits["T1b"] = self.commit("T1", {"more": "y"})
        self.publish_all("fix/test-x", "T1b")
        self.switch("test-x")
        self.publish_all("fix/test-x", "T1")
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn("moved fix/test-x back", out)
        self.assertEqual((self.current(), self.head()), ("fix/test-x", self.commits["T1"]))

    def test_test_branch_moved_back_keeps_local_commits(self):
        self.commits["T1b"] = self.commit("T1", {"more": "y"})
        self.publish_all("fix/test-x", "T1b")
        self.switch("test-x")
        (self.checkout / "mine").write_text("mine")
        self.git("add", "mine", cwd=self.checkout)
        self.git("commit", "-q", "-m", "mine", cwd=self.checkout)
        mine = self.head()
        self.publish_all("fix/test-x", "T1")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertIn("was rewritten", out)
        self.assertIn("has 1 commit(s) of its own", out)
        self.assertEqual(self.head(), mine)

    def test_local_commit_and_published_fast_forward_is_named(self):
        self.switch("test-x")
        (self.checkout / "mine").write_text("mine")
        self.git("add", "mine", cwd=self.checkout)
        self.git("commit", "-q", "-m", "mine", cwd=self.checkout)
        mine = self.head()
        self.commits["T1b"] = self.commit("T1", {"more": "y"})
        self.publish_all("fix/test-x", "T1b")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertIn("moved on to", out)
        self.assertNotIn("rewritten", out)
        self.assertEqual(self.head(), mine)

    def test_stale_branch_list_is_flagged(self):
        # The seeds still have R; the mirror already has a main with a longer list.
        self.commits["R2"] = self.commit("R", {"update.sh": script(REGISTRY + "fix/new | active | | New.\n")})
        self.publish("mirror", "R2")
        code, out = self.run_update("--list-branches")
        self.assertEqual(code, 0, out)
        self.assertIn("the branch list may be out of date", out)
        code, out = self.switch("new")
        self.assertEqual(code, 1, out)
        self.assertIn("the branch list may be out of date", out)

    def test_detached_head_can_switch_back_to_main(self):
        self.git("checkout", "-q", "--detach", "HEAD", cwd=self.checkout)
        code, out = self.run_update("--check")
        self.assertEqual(code, 1, out)
        self.assertIn("./update.sh --switch main", out)
        code, out = self.switch("main")
        self.assertEqual(code, 0, out)
        self.assertEqual((self.current(), self.head()), ("main", self.commits["R"]))

    def test_deleted_retired_branch_says_so(self):
        self.git("fetch", "-q", str(self.dev), self.commits["O"], cwd=self.checkout)
        self.git("checkout", "-q", "-b", "old-branch", self.commits["O"], cwd=self.checkout)
        for repo, ref in (("delegate", "refs/heads/old-branch"), ("mirror", f"refs/namespaces/{NID}/refs/heads/old-branch")):
            self.git("push", "-q", str(self.tmp / f"{repo}.git"), f":{ref}", cwd=self.dev)
        code, out = self.run_update("--check")
        self.assertEqual(code, 1, out)
        self.assertIn("old-branch is no longer published", out)

    def test_list_and_switch_do_not_go_together(self):
        code, out = self.run_update("--list-branches", "--switch", "test-x")
        self.assertEqual(code, 1, out)
        self.assertEqual(self.current(), "main")

    def test_card_tags_become_labels(self):
        registry = (
            "main | stable | | The released version.\n"
            "fix/a | active | | [AMD] For one maker.\n"
            "fix/n | active | 1234567 | [nvidia]For another.\n"
            "fix/w | active | | [WIP] Not a card tag.\n"
            "old-n | retired | | [NVIDIA] Merged into main.\n"
        )
        self.commits["R2"] = self.commit("R", {"update.sh": script(registry)})
        self.publish_all("main", "R2")
        code, out = self.run_update("--list-branches")
        self.assertEqual(code, 0, out)
        self.assertRegex(out, r"fix/a +test +AMD\n +For one maker\.\n")
        self.assertRegex(out, r"fix/n +test +NVIDIA +issue 1234567\n +For another\.\n")
        self.assertRegex(out, r"fix/w +test +all cards\n +\[WIP\] Not a card tag\.\n")
        self.assertRegex(out, r"old-n +retired +NVIDIA\n")
        self.assertNotIn("[AMD]", out)
        self.publish_all("fix/a", "T1")
        code, out = self.switch("a")
        self.assertEqual(code, 0, out)
        code, out = self.run_update("--check")
        self.assertIn("On the test branch fix/a (for AMD cards): For one maker.", out)

    def test_control_characters_in_the_list_do_not_reach_the_terminal(self):
        registry = "main | stable | | The released version.\nfix/a | active | | Clears \x1b[2J the\tscreen \x07here.\n"
        self.commits["R2"] = self.commit("R", {"update.sh": script(registry)})
        self.publish_all("main", "R2")
        code, out = self.run_update("--list-branches")
        self.assertEqual(code, 0, out)
        self.assertIn("Clears [2J the screen here.", out)
        self.assertNotRegex(out, r"[\x00-\x08\x0b-\x1f\x7f]")

    def test_a_mirror_address_without_a_host_is_named_in_full(self):
        self.set_rad(TARGET_ERROR)
        self.env["LARP_UPDATE_URL"] = f"file://{self.tmp}/mirror.git"
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        self.assertIn(f"checked on file://{self.tmp}/mirror.git", out)

    def test_output_that_is_not_a_terminal_is_plain(self):
        for want, *args in ((0, "--list-branches"), (10, "--check"), (0, "--switch", "test-x", "--no-build")):
            code, out = self.run_update(*args)
            self.assertEqual(code, want, out)
            self.assertNotIn("\x1b", out, args)
            self.assertNotRegex(out, "[✓▸⠋]", args)
        (self.checkout / "file").write_text("mine")
        code, out = self.switch("main")
        self.assertEqual(code, 1, out)
        self.assertNotIn("\x1b", out)
        self.assertRegex(out, r"(?m)^error: these files")


UP, DOWN, ENTER = "\x1b[A", "\x1b[B", "\r"


class TerminalTest(BranchHarness):
    """The menu, the arrow-key lists and the colours, with update.sh on a pseudo-terminal."""

    def setUp(self):
        super().setUp()
        # The checkout takes the main that has the branch list, so nothing waits to be updated.
        self.git("fetch", "-q", str(self.dev), self.commits["R"], cwd=self.checkout)
        self.git("reset", "-q", "--hard", self.commits["R"], cwd=self.checkout)

    def run_terminal(self, args, steps, rows=30, cols=100, **env):
        """Runs update.sh on a terminal of rows x cols. Each step waits for its text to appear in
        the output after the step before, then types its keys. Returns the exit code and the output."""
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        proc = subprocess.Popen(
            ["bash", "./update.sh", *args], cwd=self.checkout, stdin=slave, stdout=slave, stderr=slave,
            env={**self.env, "TERM": "xterm-256color", **env}, start_new_session=True,
        )
        os.close(slave)
        out, mark, deadline = "", 0, time.time() + 60

        def read(wait):
            nonlocal out
            if not select.select([master], [], [], wait)[0]:
                return True
            try:
                data = os.read(master, 65536)
            except OSError:
                return False
            out += data.decode("utf-8", "replace")
            return bool(data)

        try:
            for text, keys in steps:
                while text not in out[mark:]:
                    self.assertLess(time.time(), deadline, f"no {text!r} in: {out[mark:]!r}")
                    self.assertTrue(read(0.05) or text in out[mark:], f"ended before {text!r}: {out!r}")
                mark = len(out)
                os.write(master, keys.encode())
            while proc.poll() is None:
                self.assertLess(time.time(), deadline, out)
                read(0.05)
            while read(0.05) and select.select([master], [], [], 0)[0]:
                pass
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait()
            os.close(master)
        return proc.returncode, out

    def assert_terminal_left_tidy(self, out):
        """The cursor is shown again, and the list was taken off the screen."""
        self.assertGreater(out.rfind("\x1b[?25h"), out.rfind("\x1b[?25l"), out)
        self.assertGreater(out.rfind("\x1b[J"), max(out.rfind("Enter choose"), out.rfind("Enter switch")), out)

    def test_menu_runs_the_chosen_action(self):
        code, out = self.run_terminal((), [("Enter choose", DOWN * 2 + ENTER), ("Enter menu", "q")])
        self.assertEqual(code, 0, out)
        self.assertIn("VIcious updater", out)
        self.assertIn("\x1b[36mmain\x1b[0m", out)
        self.assertIn("▸ \x1b[0m\x1b[1mCheck for updates", out)
        self.assertIn("✓ \x1b[0m\x1b[1mUp to date\x1b[0m", out)
        self.assert_terminal_left_tidy(out)
        self.assertEqual(self.head(), self.commits["R"])

    def test_menu_keys(self):
        # j and k move too, a key that means nothing and an unknown escape sequence are ignored,
        # and the list stops at its ends: three ups from the top still leave Update and build.
        keys = "jjkx\x1b[5~" + UP * 3 + DOWN * 2
        code, out = self.run_terminal((), [("Enter choose", keys + ENTER), ("Enter menu", "q")])
        self.assertEqual(code, 0, out)
        self.assertIn("\x1b[1mCheck for updates", out.split("\x1b[J")[-1])
        code, out = self.run_terminal((), [("Enter choose", "q")])
        self.assertEqual(code, 0, out)
        self.assertNotIn("Enter menu", out)
        self.assert_terminal_left_tidy(out)

    def test_failed_build_says_where_the_folder_is_and_what_to_do(self):
        self.commits["R2"] = self.commit("R", {"build.sh": "#!/bin/sh\necho 'error: boom' >&2\nexit 3\n"})
        self.publish_all("main", "R2")
        code, out = self.run_update("--yes")
        self.assertEqual(code, 3, out)
        self.assertIn(f"the build failed. This folder is on main at {self.commits['R2'][:7]}", out)
        self.assertIn("./update.sh --rebuild", out)
        code, out = self.run_terminal((), [("Enter choose", DOWN * 5 + ENTER), ("Enter menu", "q")])
        self.assertEqual(code, 3, out)
        self.assertIn("choose Rebuild from the menu", out)
        self.assertNotIn("./update.sh --rebuild", out)

    def test_check_from_the_menu_offers_the_update(self):
        self.commits["R2"] = self.commit("R", {"build.sh": FAKE_BUILD})
        self.publish_all("main", "R2")
        steps = [("Enter choose", DOWN * 2 + ENTER), ("Update and build now?", "n" + ENTER), ("Enter menu", "q")]
        code, out = self.run_terminal((), steps)
        self.assertEqual(code, 10, out)
        self.assertEqual(self.head(), self.commits["R"])
        steps[1] = ("Update and build now?", ENTER)
        code, out = self.run_terminal((), steps)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.head(), self.commits["R2"], out)
        self.assertIn("Built", out)
        # Taking the update did not ask Radicle a second time.
        self.assertEqual((self.tmp / "calls").read_text().count(" rad sync"), 2)

    def test_branch_list_with_arrow_keys(self):
        code, out = self.run_terminal(("--switch", "--no-build"), [("Enter switch", DOWN + ENTER)])
        self.assertEqual(code, 0, out)
        self.assertEqual(self.current(), "fix/test-x")
        self.assertIn("Which branch?", out)
        self.assertIn("Tests X | with a bar in it.", out)
        self.assertIn("2 more are retired or not published yet", out)
        self.assertIn("\x1b[35mall cards", out)
        self.assert_terminal_left_tidy(out)
        # q leaves the list with nothing changed.
        code, out = self.run_terminal(("--switch",), [("Enter switch", "q")])
        self.assertEqual(code, 0, out)
        self.assertIn("Nothing was changed.", out)
        self.assertEqual(self.current(), "fix/test-x")

    def test_leaving_the_branch_list_returns_to_the_menu(self):
        steps = [("Enter choose", DOWN + ENTER), ("Enter switch", "q"), ("Enter choose", "q")]
        code, out = self.run_terminal((), steps)
        self.assertEqual(code, 0, out)
        self.assertEqual(self.current(), "main")
        self.assertNotIn("Enter menu", out)

    def test_menu_comes_back_after_an_action(self):
        # An Enter pressed while the action ran is not taken for the answer, and a second Enter
        # right behind the answer does not choose Update and build from the menu that comes back.
        steps = [("Enter choose", DOWN * 2 + ENTER + ENTER), ("Enter menu", ENTER + ENTER), ("Enter choose", DOWN + ENTER),
                 ("Enter switch", DOWN + ENTER), ("Enter menu", "x" + ENTER), ("Enter choose", "q")]
        code, out = self.run_terminal((), steps)
        self.assertEqual(code, 0, out)
        self.assertEqual(out.count("Up to date"), 1)
        self.assertNotIn("Update and build\x1b[0m\n", out)
        self.assertEqual(self.current(), "fix/test-x")
        # The line above the menu is shown again, with the branch as it is now.
        self.assertEqual(out.count("VIcious updater"), 3)
        self.assertIn("\x1b[35mfix/test-x\x1b[0m", out.split("VIcious updater")[-1])
        self.assert_terminal_left_tidy(out)

    def test_menu_swaps_between_main_and_the_test_branch(self):
        registry = "main | stable | | Released.\nexperimental | active | | Patches under test.\nfix/a | active | | A.\n"
        quick_script = script(registry).replace('quick_branch=""', 'quick_branch=experimental', 1)
        self.commits["R2"] = self.commit("R", {"update.sh": quick_script, "build.sh": FAKE_BUILD})
        self.commits["E1"] = self.commit("R2", {"more": "y"})
        self.publish_all("main", "R2")
        self.publish_all("experimental", "E1")
        self.publish_all("fix/a", "E1")
        self.git("fetch", "-q", str(self.dev), self.commits["R2"], cwd=self.checkout)
        self.git("reset", "-q", "--hard", self.commits["R2"], cwd=self.checkout)
        steps = [("Switch to experimental", DOWN + ENTER), ("Enter menu", ENTER), ("Switch to main", DOWN + ENTER), ("Enter menu", "q")]
        code, out = self.run_terminal((), steps[:2] + [("Enter choose", "q")])
        self.assertEqual(code, 0, out)
        self.assertEqual((self.current(), self.head()), ("experimental", self.commits["E1"]))
        self.assertIn("Switch to main", out.split("Enter menu")[-1])
        code, out = self.run_terminal((), steps[2:])
        self.assertEqual(code, 0, out)
        self.assertEqual((self.current(), self.head()), ("main", self.commits["R2"]))
        # From any other test branch that row goes back to main as well.
        self.switch("fix/a")
        code, out = self.run_terminal((), steps[2:])
        self.assertEqual(code, 0, out)
        self.assertEqual(self.current(), "main")

    def test_menu_fits_an_80_column_terminal(self):
        code, out = self.run_terminal((), [("Enter choose", "q")], rows=24, cols=80)
        self.assertEqual(code, 0, out)
        self.assertIn("Update and build", out)
        self.assertNotIn("Switch to \x1b", out)
        self.assertNotIn("Which number?", out)

    def test_card_colours(self):
        registry = "main | stable | | Released.\nfix/a | active | | [AMD] A.\nfix/n | active | | [NVIDIA] N.\nfix/i | active | | [Intel] I.\n"
        self.commits["R2"] = self.commit("R", {"update.sh": script(registry)})
        self.publish_all("main", "R2")
        code, out = self.run_terminal(("--list-branches",), [])
        self.assertEqual(code, 0, out)
        for colour, cards in ((31, "AMD"), (32, "NVIDIA"), (34, "Intel")):
            self.assertIn(f"\x1b[{colour}m{cards}", out)
        # Bold red and bold green are kept for errors and results.
        self.assertNotRegex(out, r"\x1b\[1m\x1b\[3[12]m(AMD|NVIDIA)")

    def test_no_color(self):
        steps = [("Enter choose", DOWN + ENTER), ("Enter switch", DOWN + ENTER), ("Enter menu", "q")]
        code, out = self.run_terminal((), steps, NO_COLOR="1")
        self.assertNotRegex(out, r"\x1b\[[0-9;]*m")
        self.assertIn("▸ fix/test-x", out)
        self.assertEqual(self.current(), "fix/test-x")

    def test_long_text_is_wrapped_to_the_terminal(self):
        words = " ".join(f"word{i}" for i in range(60))
        self.commits["R2"] = self.commit("R", {"update.sh": script(f"main | stable | | {words}\n")})
        self.publish_all("main", "R2")
        code, out = self.run_terminal(("--list-branches",), [], cols=70)
        self.assertEqual(code, 0, out)
        lines = [re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", line) for line in out.replace("\r", "").split("\n")]
        described = [line for line in lines if "word" in line]
        self.assertGreater(len(described), 5, out)
        self.assertTrue(all(len(line) < 70 and line.startswith("      word") for line in described), described)
        self.assertEqual(" ".join(line.strip() for line in described), words)

    def test_numbered_list_where_arrow_keys_cannot_work(self):
        # A terminal that cannot move its cursor, and one too small for the list.
        for env, size in (({"TERM": "dumb"}, (30, 100)), ({}, (6, 100)), ({}, (30, 40))):
            self.git("checkout", "-q", "main", cwd=self.checkout)
            steps = [("Which number?", "9" + ENTER), ("there is no number 9", "")]
            code, out = self.run_terminal(("--switch", "--no-build"), steps, *size, **env)
            self.assertEqual(code, 1, out)
            code, out = self.run_terminal(("--switch", "--no-build"), [("Which number?", "2" + ENTER)], *size, **env)
            self.assertEqual(code, 0, out)
            self.assertEqual(self.current(), "fix/test-x", out)
            self.assertNotIn("\x1b[?25l", out)
        code, out = self.run_terminal((), [("Which number?", "9" + ENTER), ("Enter or q quits", "q" + ENTER)], TERM="dumb")
        self.assertEqual(code, 0, out)
        self.assertNotIn("there is no number q", out)
        self.assertNotIn("\x1b", out)
        # After an action the numbered menu comes back too, and q leaves. A terminal too small for
        # the arrow-key menu asks the same way as one that cannot move its cursor. (Still on
        # fix/test-x from above, so row 2 is Switch to main and row 4 is Check for updates.)
        for env, size in (({"TERM": "dumb"}, (30, 100)), ({}, (6, 100))):
            steps = [("Which number?", "4" + ENTER), ("q and Enter to quit", ENTER), ("Which number?", "4" + ENTER),
                     ("q and Enter to quit", "q" + ENTER)]
            code, out = self.run_terminal((), steps, *size, **env)
            self.assertEqual(code, 0, out)
            self.assertEqual(out.count("Up to date"), 2)
            self.assertNotIn("Enter menu", out)
            if env:
                self.assertNotIn("\x1b", out)

    def test_numbered_list_when_a_line_of_the_list_would_wrap(self):
        # The rows fit 40 columns; the heading above them does not.
        registry = "main | stable | | Released.\nfix/a | active | | Short.\n"
        self.commits["R2"] = self.commit("R", {"update.sh": script(registry)})
        self.publish_all("main", "R2")
        self.publish_all("fix/a", "T1")
        code, out = self.run_terminal(("--switch", "--no-build"), [("Enter switch", "q")], cols=60)
        self.assertEqual(code, 0, out)
        self.assertIn("\x1b[?25l", out)
        code, out = self.run_terminal(("--switch", "--no-build"), [("Which number?", ENTER)], cols=40)
        self.assertEqual(code, 0, out)
        self.assertNotIn("\x1b[?25l", out)
        # A word longer than the window cannot be wrapped.
        registry = f"main | stable | | Released.\nfix/a | active | | See {'x' * 70} for more.\n"
        self.commits["R3"] = self.commit("R2", {"update.sh": script(registry)})
        self.publish_all("main", "R3")
        code, out = self.run_terminal(("--switch", "--no-build"), [("Which number?", ENTER)], cols=60)
        self.assertEqual(code, 0, out)
        self.assertNotIn("\x1b[?25l", out)

    def test_no_list_when_no_branch_can_be_switched_to(self):
        self.commits["R2"] = self.commit("R", {"update.sh": script("old | retired | | Merged into main.\n")})
        self.publish_all("main", "R2")
        code, out = self.run_terminal(("--switch", "--no-build"), [])
        self.assertEqual(code, 1, out)
        self.assertIn("no branch to switch to", out)

    def test_spinner_shows_while_radicle_is_asked_and_goes_away(self):
        self.write_exec(
            self.tmp / "bin" / "rad",
            f'#!/bin/sh\n[ "$1" != --version ] || {{ echo "{RAD_VERSION}"; exit 0; }}\nsleep 1\ncat "$FAKE_RAD_OUT"\n',
        )
        code, out = self.run_terminal(("--check",), [])
        self.assertEqual(code, 0, out)
        self.assertRegex(out, r"⠋\x1b\[0m Checking Radicle seeds")
        self.assertGreater(out.rfind("\r\x1b[K"), out.rfind("Checking Radicle seeds"))
        self.assertIn("Up to date", out.split("\r\x1b[K")[-1])
        # A line longer than the terminal is cut, because a wrapped line could not be taken away.
        # The mirror answers slowly here, so its line, which is the long one, is seen spinning.
        self.set_rad(TARGET_ERROR)
        self.write_exec(
            self.tmp / "bin" / "git",
            f'#!/bin/sh\ncase " $* " in *" fetch "*mirror.git*) sleep 0.5 ;; esac\nexec {shutil.which("git")} "$@"\n',
        )
        code, out = self.run_terminal(("--check",), [], cols=40, LARP_UPDATE_URL=str(self.tmp / "mirror.git"))
        spun = re.findall(r"\r\x1b\[K\x1b\[36m.\x1b\[0m ([^\r\n]*)", out)
        self.assertTrue(all(len(text) <= 30 for text in spun), spun)
        self.assertTrue(any(len(text) == 30 and "mirror" not in text[:9] and "Radicle" not in text for text in spun), spun)


class GitDefaultUpstreamTest(Harness):
    """Default VIcious mode: plain Git upstream (LARP_UPDATE_RID/NID unset), never invoking rad."""

    def setUp(self):
        super().setUp()
        self.env.pop("LARP_UPDATE_RID", None)
        self.env.pop("LARP_UPDATE_NID", None)

    def test_default_upstream_fast_forwards_without_calling_rad(self):
        self.publish("mirror", "A")
        code, out = self.run_update("--check")
        self.assertEqual(code, 0, out)
        self.assertIn("Up to date (main at", out)
        self.assertNotIn("Radicle", out)
        self.assertNotIn("not signature-checked", out)

        self.publish("mirror", "B")
        code, out = self.run_update("--check")
        self.assertEqual(code, 10, out)
        self.assertIn("1 new commit on main", out)
        self.assertNotIn("Radicle", out)

        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertEqual(self.head(), self.commits["B"])
        calls = (self.tmp / "calls").read_text() if (self.tmp / "calls").exists() else ""
        self.assertNotIn("rad ", calls)

    def test_default_upstream_refuses_dirty_and_diverged_main(self):
        self.publish("mirror", "B")
        (self.checkout / "file").write_text("dirty")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertEqual(self.head(), self.commits["A"])

        self.git("checkout", "--", "file", cwd=self.checkout)
        (self.checkout / "local").write_text("x")
        self.git("add", "local", cwd=self.checkout)
        self.git("commit", "-q", "-m", "local", cwd=self.checkout)
        code, out = self.run_update("--check")
        self.assertEqual(code, 1, out)
        self.assertIn("diverged", out)

    def test_default_upstream_is_strictly_ff_only_on_non_main_branches(self):
        # Even when a non-main branch has commits pushed to a personal remote, default Git mode
        # must NEVER reset on remote rewind or divergence.
        self.git("checkout", "-q", "-b", "my-branch", self.commits["B"], cwd=self.checkout)
        personal = self.tmp / "personal.git"
        self.git("init", "-q", "--bare", str(personal))
        self.git("remote", "add", "personal", str(personal), cwd=self.checkout)
        self.git("push", "-q", "personal", "my-branch", cwd=self.checkout)
        self.git("fetch", "-q", "personal", cwd=self.checkout)
        self.git("update-ref", "refs/larp-update/my-branch", self.commits["B"], cwd=self.checkout)

        # Remote rewinds my-branch to A: local stays ahead at B, never reset.
        self.publish("mirror", "A", "refs/heads/my-branch")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 0, out)
        self.assertIn("ahead of the published", out)
        self.assertEqual(self.head(), self.commits["B"])

        # Remote diverges to an independent commit D: refused cleanly, local stays at B.
        self.git("checkout", "-q", "--detach", self.commits["A"], cwd=self.dev)
        (self.dev / "other").write_text("diverge")
        self.git("add", "other", cwd=self.dev)
        self.git("commit", "-q", "-m", "D", cwd=self.dev)
        self.commits["D"] = self.git("rev-parse", "HEAD", cwd=self.dev)
        self.publish("mirror", "D", "refs/heads/my-branch")
        code, out = self.run_update("--no-build")
        self.assertEqual(code, 1, out)
        self.assertIn("local my-branch has diverged", out)
        self.assertEqual(self.head(), self.commits["B"])

    def test_radicle_fallback_to_default_github_upstream_never_resets(self):
        # Even with LARP_UPDATE_RID set, falling back to the default GitHub upstream URL
        # when Radicle fails must stay strictly fast-forward only (no reset on rewind/divergence).
        self.git("checkout", "-q", "-b", "experimental", self.commits["B"], cwd=self.checkout)
        self.git("update-ref", "refs/larp-update/experimental", self.commits["B"], cwd=self.checkout)
        self.publish("mirror", "A", "refs/heads/experimental")
        self.set_rad(TARGET_ERROR)
        real_git = shutil.which("git")
        mirror = str(self.tmp / "mirror.git")
        self.write_exec(
            self.tmp / "bin" / "git",
            f'#!/bin/sh\n'
            f'for a in "$@"; do\n'
            f'  if [ "$a" = "https://github.com/ligmaSec/VIcious.git" ]; then\n'
            f'    set -- "$@" "{mirror}"\n'
            f'  else\n'
            f'    set -- "$@" "$a"\n'
            f'  fi\n'
            f'  shift\n'
            f'done\n'
            f'exec {real_git} "$@"\n',
        )
        env = dict(self.env)
        env.pop("LARP_UPDATE_URL", None)
        env["LARP_UPDATE_RID"] = "rad:test"
        res = subprocess.run(
            ["bash", str(self.checkout / "update.sh"), "--no-build"],
            cwd=self.checkout,
            env=env,
            text=True,
            capture_output=True,
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("ahead of the published", res.stdout + res.stderr)
        self.assertEqual(self.head(), self.commits["B"])

    def test_default_url_points_to_vicious_github(self):
        text = (ROOT / "update.sh").read_text()
        self.assertIn("https://github.com/ligmaSec/VIcious.git", text)
        self.assertNotIn("z2tadPKSM3uTodtWFW6Fxwco7aksS", text)
        self.assertNotIn("iris.radicle.network", text)


if __name__ == "__main__":
    unittest.main()
