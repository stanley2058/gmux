"""Vendor a tagged libghostty-vt release, its Zig packages and gmux's local patches."""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import subprocess
import tarfile
import tempfile
from dataclasses import asdict, dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SOURCE_REPO = "https://github.com/ghostty-org/ghostty"
RELEASE_URL = "https://release.files.ghostty.org/libghostty-vt"
# Published in PACKAGING-LIBGHOSTTY.md, the same key that signs Ghostty releases.
MINISIGN_KEY = "RWQlAjJC23149WL2sEpT/l0QKy7hMIFhYdQOFy0Z7z7PbneUgvlsnYcV"


@dataclass
class VendorMetadata:
    source_repo: str
    source_tag: str
    source_commit: str
    source_archive: str
    source_archive_sha256: str
    deps_archive: str
    deps_archive_sha256: str


def parse_archive_root(archive: Path) -> str:
    with tarfile.open(archive, "r:gz") as tar:
        roots = {
            member.name.split("/", 1)[0]
            for member in tar.getmembers()
            if member.name and member.name != "."
        }
    if len(roots) != 1:
        raise ValueError(f"expected exactly one archive root in {archive}, found {sorted(roots)}")
    return next(iter(roots))


def parse_checksums(text: str) -> dict[str, str]:
    checksums = {}
    for line in text.splitlines():
        digest, separator, name = line.partition("  ")
        if separator:
            checksums[name.strip()] = digest
    return checksums


def verify_checksum(archive: Path, checksums: dict[str, str]) -> str:
    expected = checksums.get(archive.name)
    if expected is None:
        raise ValueError(f"no published checksum for {archive.name}")
    actual = hashlib.sha256(archive.read_bytes()).hexdigest()
    if actual != expected:
        raise ValueError(f"checksum mismatch for {archive.name}: expected {expected}, got {actual}")
    return actual


def tag_commit(repo: str, tag: str) -> str:
    output = subprocess.check_output(
        ["git", "ls-remote", repo, f"refs/tags/{tag}", f"refs/tags/{tag}^{{}}"], text=True
    )
    refs = dict(reversed(line.split("\t", 1)) for line in output.splitlines())
    # An annotated tag lists its own object first and the commit as `^{}`.
    commit = refs.get(f"refs/tags/{tag}^{{}}") or refs.get(f"refs/tags/{tag}")
    if commit is None:
        raise ValueError(f"tag {tag} not found in {repo}")
    return commit


def download(url: str, destination: Path) -> None:
    # The release host rejects urllib's default user agent.
    subprocess.run(
        ["curl", "-fsSL", "--retry", "3", "--max-time", "300", "-o", str(destination), url],
        check=True,
    )


def verify_signature(path: Path) -> None:
    if shutil.which("minisign") is None:
        print("warning: minisign is not installed, so the release signature was not checked")
        return
    subprocess.run(["minisign", "-V", "-P", MINISIGN_KEY, "-m", str(path)], check=True)


def extract(archive: Path, destination: Path) -> None:
    root = parse_archive_root(archive)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp_dir:
        with tarfile.open(archive, "r:gz") as tar:
            tar.extractall(temp_dir, filter="data")
        if destination.exists():
            shutil.rmtree(destination)
        shutil.move(Path(temp_dir) / root, destination)


def apply_local_patches(patch_dir: Path) -> list[str]:
    patches = sorted(patch_dir.glob("*.patch"))
    for patch in patches:
        subprocess.run(["git", "apply", str(patch)], cwd=REPO_ROOT, check=True)
    return [patch.name for patch in patches]


def vendor(version: str, vendor_dir: Path) -> VendorMetadata:
    tag = f"vt-{version}"
    base = f"{RELEASE_URL}/{version}"
    source_name = f"libghostty-vt-{version}.tar.gz"
    deps_name = f"libghostty-vt-{version}-deps.tar.gz"

    with tempfile.TemporaryDirectory() as temp_dir:
        downloads = Path(temp_dir)
        for name in ["SHA256SUMS", "SHA256SUMS.minisig", source_name, deps_name]:
            download(f"{base}/{name}", downloads / name)
        verify_signature(downloads / "SHA256SUMS")
        checksums = parse_checksums((downloads / "SHA256SUMS").read_text())
        source_sha256 = verify_checksum(downloads / source_name, checksums)
        deps_sha256 = verify_checksum(downloads / deps_name, checksums)
        commit = tag_commit(SOURCE_REPO, tag)
        extract(downloads / source_name, vendor_dir / "libghostty-vt")
        extract(downloads / deps_name, vendor_dir / "libghostty-vt-deps")

    return VendorMetadata(
        source_repo=SOURCE_REPO,
        source_tag=tag,
        source_commit=commit,
        source_archive=f"{base}/{source_name}",
        source_archive_sha256=source_sha256,
        deps_archive=f"{base}/{deps_name}",
        deps_archive_sha256=deps_sha256,
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="libghostty-vt release to vendor, for example 1.1.0")
    args = parser.parse_args()

    vendor_dir = REPO_ROOT / "vendor"
    metadata = vendor(args.version, vendor_dir)
    (vendor_dir / "libghostty-vt.vendor.json").write_text(
        json.dumps(asdict(metadata), indent=2) + "\n"
    )
    print(f"vendored {metadata.source_tag} ({metadata.source_commit})")
    # Last, so a patch that no longer applies leaves the new source in place to rebase it on.
    for patch in apply_local_patches(vendor_dir / "patches" / "libghostty-vt"):
        print(f"applied {patch}")
    print("next: git add -f vendor/libghostty-vt vendor/libghostty-vt-deps")


if __name__ == "__main__":
    main()
