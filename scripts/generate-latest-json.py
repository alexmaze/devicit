#!/usr/bin/env python3
"""Generate latest.json update manifest for Devicit macOS releases."""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path


def parse_sha256sums(text: str) -> dict[str, str]:
    sums: dict[str, str] = {}
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2:
            continue
        digest = parts[0].lower()
        filename = parts[-1].lstrip("*")
        if len(digest) == 64 and all(c in "0123456789abcdef" for c in digest):
            sums[filename] = digest
    return sums


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def build_manifest(
    *,
    version: str,
    tag: str,
    repo: str,
    published_at: str,
    html_url: str,
    notes: str,
    arch: str,
    zip_path: Path,
    sha256sums_path: Path | None = None,
) -> dict:
    clean_version = version.strip().lstrip("v")
    clean_tag = tag.strip() or f"v{clean_version}"
    filename = zip_path.name
    size = zip_path.stat().st_size

    digest: str | None = None
    if sha256sums_path is not None and sha256sums_path.is_file():
        sums = parse_sha256sums(sha256sums_path.read_text(encoding="utf-8"))
        digest = sums.get(filename)
    if not digest:
        digest = sha256_file(zip_path)

    asset_url = f"https://github.com/{repo}/releases/download/{clean_tag}/{filename}"
    release_url = html_url.strip() or f"https://github.com/{repo}/releases/tag/{clean_tag}"

    return {
        "schema_version": 1,
        "version": clean_version,
        "tag": clean_tag,
        "published_at": published_at.strip(),
        "html_url": release_url,
        "notes": notes.strip(),
        "platforms": {
            f"macos-{arch}": {
                "filename": filename,
                "url": asset_url,
                "sha256": digest,
                "size": size,
            }
        },
    }


class GenerateLatestJsonTests(unittest.TestCase):
    def test_parse_sha256sums(self) -> None:
        sample = (
            "63b7dc793313151d6bfbe38b77f98ec5b81ddf3fbd3298472ab37446f11426f3  Devicit-v0.1.0-macos-arm64.dmg\n"
            "511e6e434ead878b6f21323cdddaf46d5a2e16dc48b1948874832a4eb066d60a *Devicit-v0.1.0-macos-arm64.zip\n"
        )
        parsed = parse_sha256sums(sample)
        self.assertEqual(
            parsed["Devicit-v0.1.0-macos-arm64.zip"],
            "511e6e434ead878b6f21323cdddaf46d5a2e16dc48b1948874832a4eb066d60a",
        )
        self.assertEqual(
            parsed["Devicit-v0.1.0-macos-arm64.dmg"],
            "63b7dc793313151d6bfbe38b77f98ec5b81ddf3fbd3298472ab37446f11426f3",
        )

    def test_build_manifest_uses_sums_or_computes_sha256(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            zip_path = tmp_dir / "Devicit-v0.2.0-macos-arm64.zip"
            payload = b"hello-devicit-update"
            zip_path.write_bytes(payload)
            expected_sha = hashlib.sha256(payload).hexdigest()

            manifest = build_manifest(
                version="v0.2.0",
                tag="v0.2.0",
                repo="alexmaze/devicit",
                published_at="2026-12-31T00:00:00Z",
                html_url="",
                notes="## What's Changed\n- Add auto-updater",
                arch="arm64",
                zip_path=zip_path,
            )
            self.assertEqual(manifest["schema_version"], 1)
            self.assertEqual(manifest["version"], "0.2.0")
            self.assertEqual(manifest["tag"], "v0.2.0")
            self.assertEqual(
                manifest["html_url"],
                "https://github.com/alexmaze/devicit/releases/tag/v0.2.0",
            )
            asset = manifest["platforms"]["macos-arm64"]
            self.assertEqual(asset["filename"], "Devicit-v0.2.0-macos-arm64.zip")
            self.assertEqual(asset["sha256"], expected_sha)
            self.assertEqual(asset["size"], len(payload))
            self.assertEqual(
                asset["url"],
                "https://github.com/alexmaze/devicit/releases/download/v0.2.0/Devicit-v0.2.0-macos-arm64.zip",
            )


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate latest.json update manifest.")
    parser.add_argument("--version", default="", help="SemVer version (e.g. 0.2.0)")
    parser.add_argument("--tag", default="", help="Git tag (e.g. v0.2.0)")
    parser.add_argument("--repo", default="alexmaze/devicit", help="GitHub owner/repo")
    parser.add_argument("--arch", default="arm64", help="macOS arch (arm64 or x86_64)")
    parser.add_argument("--zip", dest="zip_path", default="", help="Path to release .zip")
    parser.add_argument("--sha256sums", default="", help="Optional path to SHA256SUMS.txt")
    parser.add_argument("--published-at", default="", help="ISO-8601 published timestamp")
    parser.add_argument("--html-url", default="", help="Release HTML URL")
    parser.add_argument("--notes-file", default="", help="Optional file containing release notes")
    parser.add_argument("--notes", default="", help="Inline release notes")
    parser.add_argument("--asset-url", default="", help="Optional override asset download URL")
    parser.add_argument("--output", default="", help="Output path for latest.json")
    parser.add_argument("--self-test", action="store_true", help="Run unit tests and exit")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(GenerateLatestJsonTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    if not args.version or not args.zip_path or not args.output:
        parser.error("--version, --zip, and --output are required unless --self-test is set")

    notes = args.notes
    if args.notes_file:
        notes = Path(args.notes_file).read_text(encoding="utf-8")

    manifest = build_manifest(
        version=args.version,
        tag=args.tag,
        repo=args.repo,
        published_at=args.published_at,
        html_url=args.html_url,
        notes=notes,
        arch=args.arch,
        zip_path=Path(args.zip_path),
        sha256sums_path=Path(args.sha256sums) if args.sha256sums else None,
    )
    if args.asset_url:
        manifest["platforms"][f"macos-{args.arch}"]["url"] = args.asset_url

    out_path = Path(args.output)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {out_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
