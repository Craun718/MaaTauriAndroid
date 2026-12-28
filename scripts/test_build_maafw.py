#!/usr/bin/env python3
"""Regression coverage for MaaFramework backend checks at the APK boundary."""

# ruff: noqa: PT009, PT027 -- Follow the existing stdlib unittest workflow.

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from build_maafw import (
    BACKEND_LIBRARIES,
    REQUIRED_LIBRARIES,
    backend_for_profile,
    verify,
)


class MaaFrameworkBackendTests(unittest.TestCase):
    """Exercise backend selection and shared-object validation."""

    def test_profile_backend_is_validated(self) -> None:
        """Accept a supported profile setting and reject a request for both."""
        with tempfile.TemporaryDirectory() as directory:
            profile = Path(directory, "profile.toml")
            profile.write_text('inference_backend = "ncnn"\n', encoding="utf-8")
            self.assertEqual(backend_for_profile(profile), "ncnn")
            profile.write_text('inference_backend = "both"\n', encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "must be onnx or ncnn"):
                backend_for_profile(profile)

    def test_rejects_packaged_backend_and_transitive_dependency(self) -> None:
        """Require both archive entries and ELF dependencies to match the selected backend."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            readelf = Path("llvm-readelf")
            for library in REQUIRED_LIBRARIES | BACKEND_LIBRARIES["ncnn"]:
                (root / library).touch()

            def dependencies(command: list[Path | str], **_kwargs: object) -> str:
                if Path(command[-1]).name == "libMaaFramework.so":
                    return "(NEEDED) Shared library: [libncnn.so]"
                return ""

            with patch("build_maafw.subprocess.check_output", side_effect=dependencies):
                verify(root, "ncnn", readelf)
                opencv = root / "libopencv_world4.so"
                opencv.unlink()
                with self.assertRaisesRegex(ValueError, "missing libraries.*libopencv_world4"):
                    verify(root, "ncnn", readelf)
                opencv.touch()
                (root / "libonnxruntime.so").touch()
                with self.assertRaisesRegex(ValueError, "unexpected libraries.*libonnxruntime"):
                    verify(root, "ncnn", readelf)
                (root / "libonnxruntime.so").unlink()

            needed = "(NEEDED) Shared library: [libonnxruntime.so]"
            with (
                patch("build_maafw.subprocess.check_output", return_value=needed),
                self.assertRaisesRegex(ValueError, "unexpected dependencies.*libonnxruntime"),
            ):
                verify(root, "ncnn", readelf)
