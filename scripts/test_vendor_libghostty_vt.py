from __future__ import annotations

import hashlib
import io
import json
import re
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

from scripts.vendor_libghostty_vt import (
    parse_archive_root,
    parse_checksums,
    verify_checksum,
)

PROJECT_ROOT = Path(__file__).resolve().parent.parent
VENDORED = PROJECT_ROOT / "vendor" / "libghostty-vt"


class VendorLibghosttyVtTests(unittest.TestCase):
    def test_parse_archive_root_returns_single_top_level_directory(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            archive = Path(temp_dir) / "libghostty-vt.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                data = b"hello"
                info = tarfile.TarInfo("libghostty-vt-1.0.0/README.md")
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))

            self.assertEqual(parse_archive_root(archive), "libghostty-vt-1.0.0")

    def test_checksum_mismatch_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            archive = Path(temp_dir) / "a.tar.gz"
            archive.write_bytes(b"data")
            digest = hashlib.sha256(b"data").hexdigest()
            checksums = parse_checksums(f"{digest}  a.tar.gz\n{'0' * 64}  b.tar.gz\n")

            self.assertEqual(verify_checksum(archive, checksums), digest)
            with self.assertRaises(ValueError):
                verify_checksum(archive, {"a.tar.gz": "0" * 64})
            with self.assertRaises(ValueError):
                verify_checksum(archive, {})

    def test_vendored_tree_contains_required_upstream_files(self) -> None:
        root = Path(__file__).resolve().parent.parent / "vendor" / "libghostty-vt"
        required = [
            root / "build.zig",
            root / "build.zig.zon",
            root / "CMakeLists.txt",
            root / "dist" / "cmake" / "ghostty-vt-config.cmake.in",
            root / "include" / "ghostty" / "vt.h",
            root / "include" / "ghostty" / "vt" / "render.h",
            root / "src" / "lib_vt.zig",
        ]

        missing = [str(path.relative_to(root)) for path in required if not path.exists()]
        self.assertEqual(missing, [])

    def test_vendor_metadata_describes_vendored_release(self) -> None:
        metadata = json.loads((PROJECT_ROOT / "vendor/libghostty-vt.vendor.json").read_text())
        version = (VENDORED / "LIB_VERSION").read_text().strip()

        self.assertEqual(metadata["source_repo"], "https://github.com/ghostty-org/ghostty")
        self.assertEqual(metadata["source_tag"], f"vt-{version}")
        self.assertRegex(metadata["source_commit"], r"^[0-9a-f]{40}$")
        self.assertIn(version, metadata["source_archive"])

    def test_vendored_packages_cover_every_build_dependency(self) -> None:
        manifest = json.loads((VENDORED / "deps/libghostty-vt-third-party.json").read_text())
        missing = [
            entry["name"]
            for entry in manifest["third_party"]
            if entry["kind"] == "zig-package"
            and not (PROJECT_ROOT / "vendor/libghostty-vt-deps" / entry["hash"]).is_dir()
        ]
        self.assertEqual(missing, [])

    def test_every_vendored_file_is_tracked(self) -> None:
        # Nested .gitignore files upstream make a plain `git add` skip files.
        ignored = subprocess.run(
            ["git", "ls-files", "--others", "--ignored", "--exclude-standard", "--directory",
             "vendor/libghostty-vt", "vendor/libghostty-vt-deps"],
            cwd=PROJECT_ROOT,
            text=True,
            capture_output=True,
            check=True,
        ).stdout.splitlines()
        build_output = re.compile(r"/(\.zig-cache|zig-out|zig-pkg)/")
        self.assertEqual([path for path in ignored if not build_output.search(path)], [])

    def test_zig_version_has_a_checksum_for_every_platform(self) -> None:
        version = (PROJECT_ROOT / "vendor/zig-version").read_text().strip()
        checksums = parse_checksums((PROJECT_ROOT / "vendor/zig-checksums.txt").read_text())
        self.assertEqual(
            sorted(checksums),
            sorted(
                f"zig-{arch}-{os}-{version}.tar.xz"
                for arch in ("aarch64", "x86_64")
                for os in ("linux", "macos")
            ),
        )

    def test_vendored_source_accepts_the_pinned_zig(self) -> None:
        version = (PROJECT_ROOT / "vendor/zig-version").read_text().strip()
        manifest = (VENDORED / "build.zig.zon").read_text()
        self.assertIn(f'.minimum_zig_version = "{version}"', manifest)

    def test_local_vendor_patches_are_listed_in_patch_index(self) -> None:
        project_root = Path(__file__).resolve().parent.parent
        index = project_root / "vendor" / "libghostty-vt.patches.md"
        patch_dir = project_root / "vendor" / "patches" / "libghostty-vt"
        patches = sorted(patch_dir.glob("*.patch"))

        listed = re.findall(r"vendor/patches/libghostty-vt/[^`\s]+\.patch", index.read_text())
        self.assertEqual(
            sorted(set(listed)), [str(path.relative_to(project_root)) for path in patches]
        )

    def test_local_vendor_patches_are_applied_to_vendored_tree(self) -> None:
        project_root = Path(__file__).resolve().parent.parent
        patch_dir = project_root / "vendor" / "patches" / "libghostty-vt"

        for patch in sorted(patch_dir.glob("*.patch")):
            result = subprocess.run(
                ["git", "apply", "--check", "--reverse", str(patch.relative_to(project_root))],
                cwd=project_root,
                text=True,
                capture_output=True,
            )
            self.assertEqual(
                result.returncode,
                0,
                f"{patch.relative_to(project_root)} is not applied cleanly:\n"
                f"stdout:\n{result.stdout}\n"
                f"stderr:\n{result.stderr}",
            )

    def test_embedded_libghostty_logging_is_silenced(self) -> None:
        root = Path(__file__).resolve().parent.parent / "vendor" / "libghostty-vt"
        lib_vt = root / "src" / "lib_vt.zig"
        sys_zig = root / "src" / "terminal" / "c" / "sys.zig"
        lib_text = lib_vt.read_text()
        sys_text = sys_zig.read_text()
        self.assertIn('.logFn = @import("terminal/c/sys.zig").logFn', lib_text)
        self.assertIn("if (global.log == null) return;", sys_text)


if __name__ == "__main__":
    unittest.main()
