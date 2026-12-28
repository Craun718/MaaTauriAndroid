#!/usr/bin/env python3
"""Verify staged model selection and NCNN input shapes without running PNNX."""

# ruff: noqa: PT009, PT027 -- Follow the existing stdlib unittest workflow.

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from convert_onnx_to_ncnn import input_shapes, pending_models, pinned_pnnx


class ModelConversionTests(unittest.TestCase):
    """Check the inputs used to drive PNNX."""

    def test_ocr_supplies_two_samples_for_dynamic_axes(self) -> None:
        """Keep fixed recognition height and leave width dynamic."""
        self.assertEqual(input_shapes([0, 3, 48, 0], "rec"), ([1, 3, 48, 320], [1, 3, 48, 640]))
        self.assertEqual(input_shapes([1, 3, 0, 0], "det"), ([1, 3, 320, 320], [1, 3, 640, 640]))

    def test_neural_networks_use_the_onnx_input_shape(self) -> None:
        """Keep fixed input dimensions and reject ambiguous dynamic models."""
        shape = [1, 3, 640, 384]
        self.assertEqual(input_shapes(shape, None), (shape, shape))
        self.assertEqual(input_shapes([0, *shape[1:]], None), (shape, shape))
        with self.assertRaisesRegex(ValueError, "require a static input_shape"):
            input_shapes([1, 3, 0, 0], None)

    def test_converts_only_missing_framework_models(self) -> None:
        """Keep complete NCNN models and ignore Agent-owned models."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for path in (
                "ocr/det.onnx", "ocr/ja/rec.onnx", "ocr/ja/rec.ncnn.param",
                "ocr/ja/rec.ncnn.bin", "detect/yolo.onnx", "map/agent.onnx",
            ):
                file = root / path
                file.parent.mkdir(parents=True, exist_ok=True)
                file.touch()
            self.assertEqual(dict(pending_models([root])), {
                root / "ocr/det.onnx": "det",
                root / "detect/yolo.onnx": None,
            })

            (root / "detect/yolo.ncnn.param").touch()
            with self.assertRaisesRegex(ValueError, "incomplete existing NCNN model"):
                pending_models([root])

    def test_finds_pinned_pnnx_in_user_scripts_directory(self) -> None:
        """Accept a PNNX executable installed into the user scripts directory."""
        requirements = Path(__file__).with_name("requirements-ncnn.txt")
        expected = next(
            line.partition("==")[2]
            for line in requirements.read_text(encoding="utf-8").splitlines()
            if line.startswith("pnnx==")
        )
        with tempfile.TemporaryDirectory() as directory:
            prefix_bin = Path(directory, "prefix")
            user_bin = Path(directory, "user")
            prefix_bin.mkdir()
            user_bin.mkdir()
            executable = user_bin / "pnnx"
            executable.touch()

            def scripts_path(_name: str, scheme: str) -> str:
                return str(prefix_bin if scheme == "prefix_scheme" else user_bin)

            with (
                patch("convert_onnx_to_ncnn.os.name", "posix"),
                patch("convert_onnx_to_ncnn.version", return_value=expected),
                patch(
                    "convert_onnx_to_ncnn.sysconfig.get_preferred_scheme",
                    side_effect=lambda key: f"{key}_scheme",
                ),
                patch("convert_onnx_to_ncnn.sysconfig.get_path", side_effect=scripts_path),
            ):
                self.assertEqual(pinned_pnnx(), executable)

            with (
                patch("convert_onnx_to_ncnn.version", return_value="19990101"),
                self.assertRaisesRegex(ValueError, f"PNNX {expected} is required"),
            ):
                pinned_pnnx()
