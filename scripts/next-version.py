#!/usr/bin/env python3
"""Compute the next SemVer version and tag from git tags and Conventional Commits."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import unittest
from pathlib import Path
from typing import Iterable

SEMVER_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
BREAKING_SUBJECT_RE = re.compile(r"^[a-zA-Z]+(\([^)]+\))?!:")
BREAKING_BODY_RE = re.compile(r"(?m)^BREAKING[ -]CHANGE:")
FEAT_SUBJECT_RE = re.compile(r"^feat(\([^)]+\))?:")
SKIP_RELEASE_RE = re.compile(r"\[skip release\]", re.IGNORECASE)

BUMP_ORDER = {"none": 0, "patch": 1, "minor": 2, "major": 3}


def parse_semver(raw: str) -> tuple[int, int, int]:
    cleaned = raw.strip()
    if cleaned.startswith("v"):
        cleaned = cleaned[1:]
    match = SEMVER_RE.match(cleaned)
    if not match:
        raise ValueError(f"Invalid SemVer version: {raw!r}")
    return int(match.group(1)), int(match.group(2)), int(match.group(3))


def format_semver(version: tuple[int, int, int]) -> str:
    return f"{version[0]}.{version[1]}.{version[2]}"


def find_latest_semver_tag(tags: Iterable[str]) -> str | None:
    parsed: list[tuple[tuple[int, int, int], str]] = []
    for tag in tags:
        match = SEMVER_TAG_RE.match(tag.strip())
        if match:
            parsed.append(
                ((int(match.group(1)), int(match.group(2)), int(match.group(3))), tag.strip())
            )
    if not parsed:
        return None
    parsed.sort(key=lambda item: item[0])
    return parsed[-1][1]


def detect_bump_from_commits(commits: Iterable[tuple[str, str]]) -> str:
    level = "none"
    for subject, body in commits:
        subject = subject.strip()
        if not subject:
            continue
        if BREAKING_SUBJECT_RE.match(subject) or BREAKING_BODY_RE.search(body or ""):
            return "major"
        if FEAT_SUBJECT_RE.match(subject):
            if BUMP_ORDER["minor"] > BUMP_ORDER[level]:
                level = "minor"
        else:
            if BUMP_ORDER["patch"] > BUMP_ORDER[level]:
                level = "patch"
    return level


def apply_bump(version: tuple[int, int, int], bump: str) -> tuple[int, int, int]:
    major, minor, patch = version
    if bump == "major":
        return (major + 1, 0, 0)
    if bump == "minor":
        return (major, minor + 1, 0)
    if bump == "patch":
        return (major, minor, patch + 1)
    raise ValueError(f"Unsupported bump type: {bump!r}")


def read_cargo_version(cargo_toml: Path) -> str:
    in_package = False
    for line in cargo_toml.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_package = stripped == "[package]"
            continue
        if in_package:
            match = re.match(r'^version\s*=\s*"([^"]+)"', stripped)
            if match:
                return match.group(1)
    raise RuntimeError(f"Could not find [package].version in {cargo_toml}")


def run_git(args: list[str], cwd: Path) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
    )
    return proc.stdout


def parse_git_log_records(raw: str) -> list[tuple[str, str]]:
    commits: list[tuple[str, str]] = []
    for record in raw.split("\x1e"):
        record = record.strip("\n\r")
        if not record:
            continue
        parts = record.split("\x1f", 1)
        subject = parts[0].strip()
        body = parts[1].strip() if len(parts) > 1 else ""
        if subject:
            commits.append((subject, body))
    return commits


def compute_release_plan(
    repo_root: Path,
    bump_mode: str = "auto",
    explicit_version: str = "",
) -> dict[str, str]:
    all_tags = [
        line.strip()
        for line in run_git(["tag", "-l", "v[0-9]*.[0-9]*.[0-9]*"], repo_root).splitlines()
        if line.strip()
    ]
    latest_tag = find_latest_semver_tag(all_tags)
    prev_tag = latest_tag or ""

    if explicit_version.strip():
        ver_tuple = parse_semver(explicit_version)
        version = format_semver(ver_tuple)
        tag = f"v{version}"
        if tag in set(all_tags):
            raise RuntimeError(f"Tag {tag} already exists")
        return {
            "should_release": "true",
            "version": version,
            "tag": tag,
            "prev_tag": prev_tag,
        }

    head_tags = [
        line.strip()
        for line in run_git(["tag", "--points-at", "HEAD"], repo_root).splitlines()
        if SEMVER_TAG_RE.match(line.strip())
    ]
    if head_tags and bump_mode == "auto":
        return {
            "should_release": "false",
            "version": "",
            "tag": "",
            "prev_tag": prev_tag,
            "reason": f"HEAD already tagged ({head_tags[0]})",
        }

    head_msg = run_git(["log", "-1", "--format=%B", "HEAD"], repo_root)
    if bump_mode == "auto" and SKIP_RELEASE_RE.search(head_msg):
        return {
            "should_release": "false",
            "version": "",
            "tag": "",
            "prev_tag": prev_tag,
            "reason": "HEAD commit requests [skip release]",
        }

    if latest_tag is None:
        base_tuple = parse_semver(read_cargo_version(repo_root / "Cargo.toml"))
        next_tuple = base_tuple if bump_mode == "auto" else apply_bump(base_tuple, bump_mode)
    else:
        log_out = run_git(["log", "--format=%s%x1f%b%x1e", f"{latest_tag}..HEAD"], repo_root)
        commits = parse_git_log_records(log_out)
        if not commits and bump_mode == "auto":
            return {
                "should_release": "false",
                "version": "",
                "tag": "",
                "prev_tag": prev_tag,
                "reason": f"No commits since {latest_tag}",
            }
        bump = detect_bump_from_commits(commits) if bump_mode == "auto" else bump_mode
        if bump == "none":
            return {
                "should_release": "false",
                "version": "",
                "tag": "",
                "prev_tag": prev_tag,
                "reason": f"No releasable commits since {latest_tag}",
            }
        next_tuple = apply_bump(parse_semver(latest_tag), bump)

    version = format_semver(next_tuple)
    tag = f"v{version}"
    if tag in set(all_tags):
        raise RuntimeError(f"Computed tag {tag} already exists")
    return {
        "should_release": "true",
        "version": version,
        "tag": tag,
        "prev_tag": prev_tag,
    }


def write_github_output(path: Path, data: dict[str, str]) -> None:
    with path.open("a", encoding="utf-8") as fh:
        for key in ("should_release", "version", "tag", "prev_tag"):
            fh.write(f"{key}={data.get(key, '')}\n")


class NextVersionTests(unittest.TestCase):
    def test_semver_sorting_numeric(self) -> None:
        tags = ["v0.2.0", "v0.10.0", "v0.9.9", "v1.0.0-rc.1", "latest"]
        self.assertEqual(find_latest_semver_tag(tags), "v0.10.0")

    def test_bump_detection(self) -> None:
        self.assertEqual(
            detect_bump_from_commits([("fix(ui): remove flicker", "")]),
            "patch",
        )
        self.assertEqual(
            detect_bump_from_commits(
                [
                    ("perf: speed up decode", ""),
                    ("feat(ios): add scroll support", ""),
                ]
            ),
            "minor",
        )
        self.assertEqual(
            detect_bump_from_commits([("feat(cli)!: drop legacy flag", "")]),
            "major",
        )
        self.assertEqual(
            detect_bump_from_commits(
                [("refactor: rewrite config", "BREAKING CHANGE: new schema")]
            ),
            "major",
        )
        self.assertEqual(detect_bump_from_commits([]), "none")

    def test_apply_bump(self) -> None:
        self.assertEqual(apply_bump((0, 1, 0), "patch"), (0, 1, 1))
        self.assertEqual(apply_bump((0, 1, 9), "minor"), (0, 2, 0))
        self.assertEqual(apply_bump((0, 9, 4), "major"), (1, 0, 0))

    def test_parse_git_log_records(self) -> None:
        raw = "feat: add A\x1fbody line 1\nbody line 2\x1e\nfix: bug B\x1f\x1e"
        self.assertEqual(
            parse_git_log_records(raw),
            [("feat: add A", "body line 1\nbody line 2"), ("fix: bug B", "")],
        )


def main() -> int:
    parser = argparse.ArgumentParser(description="Compute next SemVer release tag.")
    parser.add_argument(
        "--bump",
        choices=["auto", "patch", "minor", "major"],
        default="auto",
        help="Version bump mode (default: auto).",
    )
    parser.add_argument(
        "--version",
        default="",
        help="Optional explicit SemVer version (e.g. 1.0.0).",
    )
    parser.add_argument(
        "--github-output",
        default="",
        help="Path to GITHUB_OUTPUT file to append outputs.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in unit tests and exit.",
    )
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(NextVersionTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    repo_root = Path(__file__).resolve().parent.parent
    plan = compute_release_plan(repo_root, bump_mode=args.bump, explicit_version=args.version)
    for key, value in plan.items():
        print(f"{key}={value}")
    if args.github_output:
        write_github_output(Path(args.github_output), plan)
    return 0


if __name__ == "__main__":
    sys.exit(main())
