#!/usr/bin/env python3
"""Verify staged model selection and NCNN input shapes without running PNNX."""

# ruff: noqa: PT009, PT027 -- Follow the existing stdlib unittest workflow.

from __future__ import annotations

import tempfile
import unittest
from importlib.metadata import PackagePath
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from convert_onnx_to_ncnn import (
    EXTERNAL_DATA_LOCATION,
    input_shapes,
    pending_models,
    pinned_pnnx,
    stage_onnx_model,
)


class _FakeDistribution:
    def __init__(self, version: str, site_packages: Path, files: list[PackagePath] | None) -> None:
        self.version = version
        self._site_packages = site_packages
        self.files = files

    def locate_file(self, path: str | PackagePath) -> Path:
        return self._site_packages / str(path)


def _fake_model(*locations: str) -> object:
    initializers = [
        SimpleNamespace(
            data_location=EXTERNAL_DATA_LOCATION,
            external_data=[SimpleNamespace(key="location", value=location)],
        )
        for location in locations
    ]
    return SimpleNamespace(graph=SimpleNamespace(initializer=initializers, node=[]))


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

    def test_binds_pnnx_executable_to_the_checked_distribution(self) -> None:
        """Select the executable from the checked distribution even when prefix also has pnnx."""
        requirements = Path(__file__).with_name("requirements-ncnn.txt")
        expected = next(
            line.partition("==")[2]
            for line in requirements.read_text(encoding="utf-8").splitlines()
            if line.startswith("pnnx==")
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            prefix_bin = root / "prefix/bin"
            prefix_lib = root / "prefix/lib/site-packages"
            user_bin = root / "user/bin"
            user_lib = root / "user/lib/site-packages"
            for path in (prefix_bin, prefix_lib, user_bin, user_lib):
                path.mkdir(parents=True)
            prefix_executable = prefix_bin / "pnnx"
            prefix_executable.touch()
            prefix_executable.chmod(0o755)
            user_executable = user_bin / "pnnx"
            user_executable.touch()
            user_executable.chmod(0o755)

            recorded_dist = _FakeDistribution(
                expected,
                user_lib,
                [PackagePath("../../bin/pnnx")],
            )
            with (
                patch("convert_onnx_to_ncnn.os.name", "posix"),
                patch("convert_onnx_to_ncnn.distribution", return_value=recorded_dist),
            ):
                self.assertEqual(pinned_pnnx(), user_executable)

            unrecorded_dist = _FakeDistribution(expected, user_lib, None)
            paths = {
                ("scripts", "prefix_scheme"): str(prefix_bin),
                ("purelib", "prefix_scheme"): str(prefix_lib),
                ("platlib", "prefix_scheme"): str(prefix_lib),
                ("scripts", "user_scheme"): str(user_bin),
                ("purelib", "user_scheme"): str(user_lib),
                ("platlib", "user_scheme"): str(user_lib),
            }
            with (
                patch("convert_onnx_to_ncnn.os.name", "posix"),
                patch("convert_onnx_to_ncnn.distribution", return_value=unrecorded_dist),
                patch(
                    "convert_onnx_to_ncnn.sysconfig.get_preferred_scheme",
                    side_effect=lambda key: f"{key}_scheme",
                ),
                patch("convert_onnx_to_ncnn.sysconfig.get_path", side_effect=lambda name, scheme: paths[name, scheme]),
            ):
                self.assertEqual(pinned_pnnx(), user_executable)

            wrong_dist = _FakeDistribution("19990101", user_lib, None)
            with (
                patch("convert_onnx_to_ncnn.distribution", return_value=wrong_dist),
                self.assertRaisesRegex(ValueError, f"PNNX {expected} is required"),
            ):
                pinned_pnnx()

    def test_stages_external_onnx_weights_and_rejects_invalid_paths(self) -> None:
        """Copy referenced external data alongside model.onnx and reject escapes or missing files."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source_dir = root / "src"
            work_dir = root / "work"
            source_dir.mkdir()
            work_dir.mkdir()
            source = source_dir / "detect.onnx"
            source.write_bytes(b"onnx")
            (source_dir / "weights.data").write_bytes(b"weights")
            (source_dir / "sub").mkdir()
            (source_dir / "sub/extra.data").write_bytes(b"extra")

            staged = stage_onnx_model(source, _fake_model("weights.data", "sub/extra.data"), work_dir)
            self.assertEqual(staged.read_bytes(), b"onnx")
            self.assertEqual((work_dir / "weights.data").read_bytes(), b"weights")
            self.assertEqual((work_dir / "sub/extra.data").read_bytes(), b"extra")

            with self.assertRaisesRegex(ValueError, "missing external data file"):
                stage_onnx_model(source, _fake_model("missing.data"), work_dir)

            (root / "outside.data").write_bytes(b"escape")
            with self.assertRaisesRegex(ValueError, "escapes model directory"):
                stage_onnx_model(source, _fake_model("../outside.data"), work_dir)
