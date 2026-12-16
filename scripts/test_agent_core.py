#!/usr/bin/env python3
"""Check native distribution records and runtime packaging without compiling."""

# ruff: noqa: PT009, PT027 -- Stdlib unittest avoids an extra test runner dependency.

from __future__ import annotations

import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

from agent_runtime_versions import AGENT_LIBS, validate_runtime_zip
from build_agent_bundle import (
    CORE_PY,
    CORE_REPO,
    CORE_SHA256,
    fetch_core,
    pack_site_packages,
)
from build_agent_core import BuildError, regenerate_records, validate_records
from build_agent_native import NativeBuildError, patch_once, write_distribution


def core_tarball(payload: bytes) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        member = tarfile.TarInfo("arm64-v8a/bundle/agent-core.json")
        member.size = len(payload)
        archive.addfile(member, io.BytesIO(payload))
    return buffer.getvalue()


class CoreDownloadTests(unittest.TestCase):
    """Exercise the integrity check on downloads and existing caches."""

    def setUp(self) -> None:
        """Create a pinned fixture and use only in-memory HTTP responses."""
        self.key = ("Example/Core", "fixture-tag", "arm64-v8a")
        self.archive_bytes = core_tarball(b'{"verified": true}')
        digest = hashlib.sha256(self.archive_bytes).hexdigest()
        self.enterContext(mock.patch.dict(CORE_SHA256, {self.key: digest}))
        self.urlopen = self.enterContext(mock.patch("build_agent_bundle.urllib.request.urlopen"))
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.asset = "agent-core-3.13.15-arm64-v8a.tar.gz"
        self.archive = self.work / f"{digest}-{self.asset}"
        self.staging: list[tempfile.TemporaryDirectory] = []
        self.addCleanup(self._cleanup_staging)

    def _cleanup_staging(self) -> None:
        for item in self.staging:
            item.cleanup()

    def _fetch(self) -> Path:
        repo, tag, abi = self.key
        return fetch_core(abi, repo, tag, self.work, self.staging)

    def test_verified_download_is_cached(self) -> None:
        """Only a valid archive may reach the persistent cache."""
        (self.work / self.asset).write_bytes(core_tarball(b'{"verified": false}'))
        self.urlopen.return_value = io.BytesIO(self.archive_bytes)
        bundle = self._fetch()
        self.assertEqual((bundle / "agent-core.json").read_bytes(), b'{"verified": true}')
        self.assertEqual(self.archive.read_bytes(), self.archive_bytes)
        self.urlopen.assert_called_once_with(f"https://github.com/Example/Core/releases/download/fixture-tag/{self.asset}", timeout=120)

    def test_unverified_download_is_not_extracted_or_cached(self) -> None:
        """A valid tar with different contents must fail before the tar parser."""
        self.urlopen.return_value = io.BytesIO(core_tarball(b'{"verified": false}'))
        with mock.patch("build_agent_bundle.tarfile.open") as parser, self.assertRaisesRegex(
            SystemExit, "agent core SHA-256 mismatch",
        ):
            self._fetch()
        parser.assert_not_called()
        self.assertEqual(list(self.work.iterdir()), [])

    def test_bad_cache_cannot_reuse_an_existing_extracted_bundle(self) -> None:
        """A previous extracted manifest cannot bypass a mismatched cached archive."""
        self.archive.write_bytes(core_tarball(b'{"verified": false}'))
        legacy = self.work / "core-fixture-tag/arm64-v8a/bundle"
        legacy.mkdir(parents=True)
        (legacy / "agent-core.json").write_bytes(b'{"verified": true}')
        with mock.patch("build_agent_bundle.tarfile.open") as parser, self.assertRaisesRegex(
            SystemExit, "agent core SHA-256 mismatch",
        ):
            self._fetch()
        parser.assert_not_called()
        self.urlopen.assert_not_called()

    def test_good_cache_is_extracted_again(self) -> None:
        """Only verified archives, not their previously extracted files, are reused."""
        self.archive.write_bytes(self.archive_bytes)
        legacy = self.work / "core-fixture-tag/arm64-v8a/bundle"
        legacy.mkdir(parents=True)
        (legacy / "agent-core.json").write_bytes(b'{"verified": false}')
        bundle = self._fetch()
        self.assertEqual((bundle / "agent-core.json").read_bytes(), b'{"verified": true}')
        self.urlopen.assert_not_called()

    def test_unpinned_remote_is_rejected(self) -> None:
        """Changing any of the release coordinates cannot inherit a trusted pin."""
        self.archive.write_bytes(self.archive_bytes)
        repo, tag, abi = self.key
        for other_abi, other_repo, other_tag in ((abi, "Other/Core", tag), (abi, repo, "other-tag"), ("x86_64", repo, tag)):
            with self.assertRaisesRegex(SystemExit, "no pinned agent core SHA-256"):
                fetch_core(other_abi, other_repo, other_tag, self.work, self.staging)
        self.urlopen.assert_not_called()


class RuntimeVersionTests(unittest.TestCase):
    """Check Python and compiled runtime ZIP compatibility."""

    def setUp(self) -> None:
        """Allocate a small asset fixture."""
        self.path = Path(self.enterContext(tempfile.TemporaryDirectory())) / "runtime.zip"

    def _write_zip(self, extra: dict[str, str], abi: str = "arm64-v8a") -> None:
        with zipfile.ZipFile(self.path, "w") as archive:
            for library in ("libMaaAgentClient.so", "libMaaAgentServer.so"):
                archive.writestr(f"lib/{abi}/{library}", b"test")
            for name, value in extra.items():
                archive.writestr(name, value)

    def test_pep440_beta_matches_native_pin(self) -> None:
        """Python's version syntax must match the corresponding Git release."""
        self._write_zip({
            "bin/python3": "",
            "agent-core.json": json.dumps({"abi": "arm64-v8a", "provides": {"maafw": "6.0.0b3"}}),
        })
        validate_runtime_zip(self.path, "arm64-v8a", "v6.0.0-beta.3")

    def test_formal_release_matches_native_pin(self) -> None:
        """The official Python and native releases can be packaged together."""
        for abi in ("arm64-v8a", "x86_64"):
            with self.subTest(abi=abi):
                self._write_zip({
                    "bin/python3": "",
                    "agent-core.json": json.dumps({"abi": abi, "provides": {"maafw": "6.0.0"}}),
                }, abi=abi)
                validate_runtime_zip(self.path, abi, "v6.0.0")

    def test_incompatible_core_metadata_is_not_accepted(self) -> None:
        """Correct ZIP filenames alone do not prove native/API compatibility."""
        for abi, release, error in (
            ("arm64-v8a", "5.16.0", "MaaFramework is"),
            ("arm64-v8a", "6.0.0b3", "MaaFramework is"),
            ("x86_64", "6.0.0", "ABI is"),
        ):
            with self.subTest(abi=abi, release=release):
                self._write_zip({
                    "agent-core.json": json.dumps({"abi": abi, "provides": {"maafw": release}}),
                })
                with self.assertRaisesRegex(ValueError, error):
                    validate_runtime_zip(self.path, "arm64-v8a", "v6.0.0")

    def test_missing_python_manifest_is_not_a_compiled_runtime(self) -> None:
        """Removing the Python manifest must not bypass checks."""
        self._write_zip({"bin/python3": ""})
        with self.assertRaisesRegex(ValueError, "missing agent-core.json"):
            validate_runtime_zip(self.path, "arm64-v8a", "v6.0.0-beta.3")

    def test_compiled_manifest_does_not_require_python(self) -> None:
        """A compiled runtime can use its own version record."""
        self._write_zip({"agent-runtime.json": '{"abi":"x86_64","maafw":"v6.0.0-beta.3"}'}, abi="x86_64")
        validate_runtime_zip(self.path, "x86_64", "v6.0.0-beta.3")
        with self.assertRaisesRegex(ValueError, "MaaFramework is"):
            validate_runtime_zip(self.path, "x86_64", "v5.16.0")


class RuntimeScriptTests(unittest.TestCase):
    """Run the Python runtime CLI without the network or Android tooling."""

    def setUp(self) -> None:
        """Create resource and cache paths containing spaces."""
        self.root = Path(__file__).resolve().parents[1]
        self.scratch = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.project = self.scratch / "project folder"
        self.project.mkdir()
        self.work = self.scratch / "runtime cache"
        self.out = self.scratch / "output" / "runtime.zip"

    def _invoke(self, *args: str, **environment: str) -> subprocess.CompletedProcess[str]:
        def relative_to_checkout(path: Path) -> str:
            return os.path.relpath(path, self.root)

        return subprocess.run(
            [
                sys.executable, str(self.root / "scripts" / "build-agent-runtime.py"),
                "--project-dir", relative_to_checkout(self.project),
                "--out", relative_to_checkout(self.out), "--work", relative_to_checkout(self.work),
                *args,
            ],
            cwd=self.scratch,
            env={**os.environ, **environment},
            capture_output=True,
            check=False,
            text=True,
        )

    def test_packages_a_local_core_with_the_matching_abi_and_release(self) -> None:
        """Honor repeatable exclusions, repo-relative paths and the native cache."""
        abi, release = "x86_64", "v6.0.0-beta.2"
        core = self.scratch / "local core"
        bundle = core / abi / "bundle"
        (bundle / "bin").mkdir(parents=True)
        (bundle / "bin" / "python3").write_bytes(b"interpreter")
        (bundle / "site-packages").mkdir()
        (bundle / "agent-core.json").write_text(
            json.dumps({"abi": abi, "python": CORE_PY, "provides": {"maafw": "6.0.0b2"}}), encoding="utf-8",
        )
        (self.project / "requirements.txt").write_text("skip-first==1\nskip-second==2\n", encoding="utf-8")
        cache = self.work / "agent-libs" / release / abi
        cache.mkdir(parents=True)
        for name in AGENT_LIBS:
            (cache / name).write_bytes(name.encode())
        result = self._invoke(
            "--abi", abi, "--core", os.path.relpath(core, self.root),
            "--exclude", "skip-first", "--exclude", "skip-second", "--no-deps",
            MAAFW_VERSION=release, MAAFW_CORE_REPO="Example/Unpinned", MAAFW_CORE_TAG="unused",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("reusing cached MaaFW agent libraries", result.stdout)
        self.assertTrue((self.out.parent / "project folder-agent-dist" / abi / "bundle").is_dir())
        validate_runtime_zip(self.out, abi, release)
        with zipfile.ZipFile(self.out) as archive:
            for name in AGENT_LIBS:
                self.assertEqual(archive.read(f"lib/{abi}/{name}"), name.encode())

    def test_rejects_a_tampered_pinned_download_before_packing(self) -> None:
        """Environment overrides must go through the existing digest gate."""
        tag, abi = "agent-core-3.13.15-maafw5.16.0", "arm64-v8a"
        self.work.mkdir()
        digest = CORE_SHA256[CORE_REPO, tag, abi]
        (self.work / f"{digest}-agent-core-{CORE_PY}-{abi}.tar.gz").write_bytes(b"tampered")
        requirements = self.scratch / "custom requirements.txt"
        requirements.touch()
        result = self._invoke(
            "--requirements", os.path.relpath(requirements, self.root),
            MAAFW_VERSION="v5.16.0", MAAFW_CORE_REPO=CORE_REPO, MAAFW_CORE_TAG=tag,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("agent core SHA-256 mismatch", result.stderr)
        self.assertFalse(self.out.exists())


class NativePackagingTests(unittest.TestCase):
    """Exercise the metadata and archive boundaries used by native bindings."""

    def test_record_covers_top_level_extension(self) -> None:
        """A top-level extension must survive record regeneration and hash checks."""
        with tempfile.TemporaryDirectory() as temporary:
            site = Path(temporary)
            (site / "cv2.so").write_bytes(b"target extension")
            license_path = site / "LICENSE"
            license_path.write_text("license", encoding="utf-8")
            write_distribution(site, "opencv-python", "4.12.0", [Path("cv2.so")], [license_path])
            regenerate_records(site)
            validate_records(site)
            record = site / "opencv_python-4.12.0.dist-info/RECORD"
            self.assertIn("cv2.so,sha256=", record.read_text(encoding="utf-8"))
            (site / "cv2.so").write_bytes(b"changed extension")
            with self.assertRaisesRegex(BuildError, "hash or size mismatch"):
                validate_records(site)

    def test_record_covers_nested_extension_and_notices(self) -> None:
        """ORT's package and license files must both be recorded."""
        with tempfile.TemporaryDirectory() as temporary:
            site = Path(temporary)
            capi = site / "onnxruntime/capi"
            capi.mkdir(parents=True)
            (capi / "onnxruntime_pybind11_state.so").write_bytes(b"target extension")
            license_path = site / "LICENSE"
            license_path.write_text("license", encoding="utf-8")
            write_distribution(site, "onnxruntime", "1.23.2", [Path("onnxruntime")], [license_path])
            regenerate_records(site)
            validate_records(site)
            record = site / "onnxruntime-1.23.2.dist-info/RECORD"
            text = record.read_text(encoding="utf-8")
            self.assertIn("onnxruntime/capi/onnxruntime_pybind11_state.so,sha256=", text)
            self.assertIn("licenses/0-LICENSE,sha256=", text)

    def test_runtime_keeps_extensions_on_disk(self) -> None:
        """Zipimport must not hide native extensions or their Python package."""
        with tempfile.TemporaryDirectory() as temporary:
            site = Path(temporary)
            (site / "cv2.so").write_bytes(b"target extension")
            (site / "helper.py").write_text("VALUE = 1\n", encoding="utf-8")
            capi = site / "onnxruntime/capi"
            capi.mkdir(parents=True)
            (site / "onnxruntime/__init__.py").write_text("", encoding="utf-8")
            (capi / "onnxruntime_pybind11_state.so").write_bytes(b"target extension")
            pack_site_packages(site)
            self.assertTrue((site / "cv2.so").is_file())
            self.assertTrue((site / "onnxruntime/__init__.py").is_file())
            self.assertTrue((capi / "onnxruntime_pybind11_state.so").is_file())
            with zipfile.ZipFile(site / "pure.zip") as archive:
                self.assertIn("helper.py", archive.namelist())
                self.assertNotIn("cv2.so", archive.namelist())

    def test_patch_rejects_unknown_upstream_layout(self) -> None:
        """A changed or ambiguous upstream guard must fail before building."""
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "CMakeLists.txt"
            for text in ("upstream changed", "guard\nguard\n"):
                path.write_text(text, encoding="utf-8")
                with self.assertRaises(NativeBuildError):
                    patch_once(path, "guard", "patched")
                self.assertEqual(path.read_text(encoding="utf-8"), text)


if __name__ == "__main__":
    unittest.main()
