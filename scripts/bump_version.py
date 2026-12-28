#!/usr/bin/env python3

import pathlib
import re
import sys
import tomllib


ROOT = pathlib.Path(__file__).resolve().parents[1]
PACKAGE_NAME = "matrix-vector-bridge"
SEMVER = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")


def main() -> None:
    if len(sys.argv) != 2 or sys.argv[1] not in {"major", "minor", "patch"}:
        raise SystemExit("usage: bump_version.py <major|minor|patch>")

    manifest_path = ROOT / "Cargo.toml"
    lock_path = ROOT / "Cargo.lock"
    manifest_text = manifest_path.read_text()
    lock_text = lock_path.read_text()
    manifest = tomllib.loads(manifest_text)
    lock = tomllib.loads(lock_text)

    package = manifest["package"]
    if package["name"] != PACKAGE_NAME:
        raise SystemExit(f"unexpected package in {manifest_path}: {package['name']}")
    version = package["version"]
    match = SEMVER.fullmatch(version)
    if match is None:
        raise SystemExit(f"expected a stable major.minor.patch version, got {version!r}")

    major, minor, patch = (int(part) for part in match.groups())
    bump = sys.argv[1]
    if bump == "major":
        major, minor, patch = major + 1, 0, 0
    elif bump == "minor":
        minor, patch = minor + 1, 0
    else:
        patch += 1
    bumped_version = f"{major}.{minor}.{patch}"
    lock_packages = [
        item
        for item in lock["package"]
        if item["name"] == PACKAGE_NAME and item["version"] == version
    ]
    if len(lock_packages) != 1:
        raise SystemExit(f"expected one {PACKAGE_NAME} {version} entry in Cargo.lock")

    manifest_pattern = re.compile(
        r'(?ms)(^\[package\]\n(?:(?!^\[).*\n)*?^version\s*=\s*")'
        + re.escape(version)
        + r'(")'
    )
    updated_manifest, manifest_count = manifest_pattern.subn(
        rf"\g<1>{bumped_version}\g<2>", manifest_text, count=1
    )
    if manifest_count != 1:
        raise SystemExit("could not update the package version in Cargo.toml")

    lock_pattern = re.compile(
        r'(?ms)(^\[\[package\]\]\n(?:(?!^\[\[package\]\]).)*?'
        + r'^name = "'
        + re.escape(PACKAGE_NAME)
        + r'"\n^version = ")'
        + re.escape(version)
        + r'(")'
    )
    updated_lock, lock_count = lock_pattern.subn(
        rf"\g<1>{bumped_version}\g<2>", lock_text, count=1
    )
    if lock_count != 1:
        raise SystemExit("could not update the root package version in Cargo.lock")

    manifest_path.write_text(updated_manifest)
    lock_path.write_text(updated_lock)
    print(f"{PACKAGE_NAME}: {version} -> {bumped_version} ({bump})")


if __name__ == "__main__":
    main()
