#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""scripts/check-tool-pins.sh against a stand-in for the GitHub CLI: what it says, and what it fails for.

The real check asks GitHub for the latest release of cargo-deny and of Inno Setup, so in CI it only ever
shows today's answer. Here a `gh` that answers from files stands in: a tool that is the newest, one that
is behind (a warning, not a failure), an answer that never arrives or cannot be read (a warning too), and
the two things that do fail: a version that is not in the workflows, and two files that name two versions.
A2O_TEST_SHELL runs the script under another shell (dash, "busybox sh").
"""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "check-tool-pins.sh"
WORKFLOWS = Path(__file__).resolve().parents[2] / ".github/workflows"
SHELL = os.environ.get("A2O_TEST_SHELL", "sh").split()

# Answers repos/<owner>/<repo>/releases/latest with the tag in $STAND_IN/<owner>__<repo>; without that
# file it fails the way the real gh fails on an HTTP error: the body of the error on standard output.
GH = r"""#!/bin/sh
[ "$1" = api ] || exit 2
echo "$2" >> "$STAND_IN/asked"
[ "$3" = --jq ] && [ "$4" = .tag_name ] || exit 2
name=$(printf '%s\n' "${2#repos/}" | cut -d/ -f1,2 | sed 's|/|__|')
case $2 in
repos/*/*/releases/latest)
    [ -f "$STAND_IN/$name" ] || { printf '%s' '{"message":"Not Found","status":"404"}'; exit 1; }
    cat "$STAND_IN/$name"
    ;;
*) exit 2 ;;
esac
"""


class CheckToolPinsTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.stand_in = self.root / "github"
        self.stand_in.mkdir()
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "gh").write_text(GH)
        (tools / "gh").chmod(0o755)
        self.workflows = self.root / "workflows"
        self.workflows.mkdir()
        self.env = dict(os.environ, PATH=f"{tools}{os.pathsep}{os.environ['PATH']}",
                        STAND_IN=str(self.stand_in), A2O_PIN_CHECK_WAIT="0")
        self.latest("EmbarkStudios__cargo-deny", "0.22.3")
        self.latest("jrsoftware__issrc", "is-6_7_4")
        self.workflow("ci.yml")
        self.workflow("release.yml")

    def latest(self, name, tag):
        (self.stand_in / name).write_text(tag + "\n")

    def workflow(self, name, deny="0.22.3", inno="6.7.4"):
        lines = ["jobs:", "  one:", "    steps:", "      - name: Install", "        env:"]
        if deny:
            lines += [f"          CARGO_DENY_VERSION: {deny}", f"          CARGO_DENY_SHA256: {'ab' * 32}"]
        if inno:
            lines += [f"          INNO_SETUP_VERSION: {inno} # the installer's", f"          INNO_SETUP_SHA256: {'cd' * 32}"]
        (self.workflows / name).write_text("\n".join(lines) + "\n")

    def check(self, folder=None):
        return subprocess.run([*SHELL, str(SCRIPT), str(folder or self.workflows)], env=self.env, text=True,
                              capture_output=True, timeout=60, stdin=subprocess.DEVNULL)

    def test_tools_that_are_the_newest_pass_without_a_word_of_warning(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.splitlines(), [
            "ok  cargo-deny 0.22.3 (the latest release of EmbarkStudios/cargo-deny is 0.22.3)",
            "ok  Inno Setup 6.7.4 (the latest release of jrsoftware/issrc is 6.7.4)"])
        # A version ahead of the latest release (one marked as a pre-release there) is not behind.
        self.latest("EmbarkStudios__cargo-deny", "0.22.2")
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("::", result.stdout)

    def test_a_newer_release_is_a_warning_and_not_a_failure(self):
        # Numbers are compared as numbers: 0.22.10 is newer than 0.22.3, and 7.1.1 than 6.7.4.
        self.latest("EmbarkStudios__cargo-deny", "0.22.10")
        self.latest("jrsoftware__issrc", "is-7_1_1")
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("::warning::cargo-deny 0.22.3 is used, and EmbarkStudios/cargo-deny has released 0.22.10. "
                      "To bump: CARGO_DENY_VERSION and the SHA-256 beside it", result.stdout)
        self.assertIn("::warning::Inno Setup 6.7.4 is used, and jrsoftware/issrc has released 7.1.1.", result.stdout)
        self.assertNotIn("::error::", result.stdout)

    def test_an_answer_that_does_not_arrive_or_cannot_be_read_is_said_and_does_not_fail(self):
        (self.stand_in / "EmbarkStudios__cargo-deny").unlink()
        self.latest("jrsoftware__issrc", "nightly")
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("::warning::Could not ask EmbarkStudios/cargo-deny for its latest release (asked three times)",
                      result.stdout)
        # The body of the error is not taken for a version.
        self.assertNotIn("Not Found", result.stdout)
        asked = (self.stand_in / "asked").read_text().splitlines()
        self.assertEqual(asked.count("repos/EmbarkStudios/cargo-deny/releases/latest"), 3)
        self.assertIn("::warning::The latest release of jrsoftware/issrc is named nightly", result.stdout)

    def test_two_versions_of_one_tool_and_a_version_that_is_not_there_fail(self):
        self.workflow("release.yml", deny="0.20.2")
        result = self.check()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("::error::The workflows name cargo-deny with more than one version (0.20.2 0.22.3)", result.stdout)
        self.assertIn("ok  Inno Setup 6.7.4", result.stdout)
        self.workflow("ci.yml", inno=None)
        self.workflow("release.yml", inno=None)
        result = self.check()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("::error::No INNO_SETUP_VERSION was found", result.stdout)

    def test_the_workflows_of_this_repository_name_each_tool_once(self):
        # The real files, with the stand-in's answers: the pins are found, and the two files agree.
        result = self.check(WORKFLOWS)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len([line for line in result.stdout.splitlines() if "cargo-deny" in line]), 1)
        self.assertEqual(len([line for line in result.stdout.splitlines() if "Inno Setup" in line]), 1)


if __name__ == "__main__":
    unittest.main()
