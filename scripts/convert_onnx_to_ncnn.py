#!/usr/bin/env python3
"""Convert MaaFramework models in staged model directories using the pinned PNNX."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sysconfig
import tempfile
from importlib.metadata import distribution
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from collections.abc import Iterator
    from importlib.metadata import Distribution

    from onnx import GraphProto, ModelProto, TensorProto

NCHW_RANK = 4
EXTERNAL_DATA_LOCATION = 1
MODEL_KINDS = ("ocr", "detect", "classify")
OCR_STEMS = {"det", "rec"}
NCNN_PAIR = (".ncnn.param", ".ncnn.bin")
SIDECAR = ".ncnn.json"


def onnx_shape(model: ModelProto) -> list[int]:
    from onnx import TensorProto  # noqa: PLC0415

    initializers = {value.name for value in model.graph.initializer}
    inputs = [value for value in model.graph.input if value.name not in initializers]
    if len(inputs) != 1 or inputs[0].type.tensor_type.elem_type != TensorProto.FLOAT:
        msg = "MaaFramework conversion requires one float32 tensor input"
        raise ValueError(msg)
    return [max(0, dim.dim_value) for dim in inputs[0].type.tensor_type.shape.dim]


def input_shapes(shape: list[int], ocr_stem: str | None) -> tuple[list[int], list[int]]:
    if len(shape) != NCHW_RANK or shape[0] not in (0, 1) or shape[1] <= 0:
        msg = f"expected one NCHW input with batch 1 and a known channel count, got {shape}"
        raise ValueError(msg)
    if ocr_stem is None and not all(shape[1:]):
        msg = f"detect and classify models require a static input_shape (C, H, W) for MaaFramework, got {shape}"
        raise ValueError(msg)
    if ocr_stem == "rec" and shape[2] not in (0, 48):
        msg = f"MaaFramework NCNN OCR expects recognition height 48, got {shape[2]}"
        raise ValueError(msg)
    # PNNX needs two concrete samples to preserve dynamic OCR dimensions.
    # MaaFramework resizes detection to multiples of 32 and keeps recognition height at 48.
    height = 48 if ocr_stem == "rec" else 320
    other_height = 48 if ocr_stem == "rec" else 640
    return (
        [1, shape[1], shape[2] or height, shape[3] or 320],
        [1, shape[1], shape[2] or other_height, shape[3] or 640],
    )


def pending_models(roots: list[Path]) -> list[tuple[Path, str | None]]:
    pending: dict[Path, str | None] = {}
    for root in roots:
        for kind in MODEL_KINDS:
            for source in sorted((root / kind).rglob("*.onnx")):
                ocr = source.stem if kind == "ocr" else None
                if ocr is not None and ocr not in OCR_STEMS:
                    continue
                outputs = [source.with_suffix(suffix) for suffix in NCNN_PAIR]
                if ocr is None:
                    outputs.append(source.with_suffix(SIDECAR))
                if all(file.is_file() for file in outputs):
                    continue
                if any(file.exists() for file in outputs):
                    msg = f"{source}: incomplete existing NCNN model; provide the complete set or remove it before conversion"
                    raise ValueError(msg)
                pending[source] = ocr
    return list(pending.items())


def pnnx_executable(dist: Distribution) -> Path:
    names = ("pnnx.exe", "pnnx") if os.name == "nt" else ("pnnx",)
    for entry in dist.files or ():
        if entry.name.lower() not in names:
            continue
        candidate = Path(os.path.normpath(dist.locate_file(entry)))
        if candidate.is_file() and (os.name == "nt" or os.access(candidate, os.X_OK)):
            return candidate
    dist_root = Path(dist.locate_file("")).resolve()
    candidates: list[Path] = []
    for key in ("prefix", "user"):
        scheme = sysconfig.get_preferred_scheme(key)
        lib_dirs = {
            Path(path).resolve()
            for lib_key in ("purelib", "platlib")
            if (path := sysconfig.get_path(lib_key, scheme))
        }
        if not any(dist_root == lib_dir or dist_root.is_relative_to(lib_dir) for lib_dir in lib_dirs):
            continue
        scripts_dir = sysconfig.get_path("scripts", scheme)
        if not scripts_dir:
            continue
        for name in names:
            candidate = Path(scripts_dir) / name
            candidates.append(candidate)
            if candidate.is_file():
                return candidate
    searched = ", ".join(str(path) for path in candidates) or "package RECORD"
    msg = f"missing PNNX executable for installed distribution (checked {searched})"
    raise ValueError(msg)


def pinned_pnnx() -> Path:
    requirements = Path(__file__).with_name("requirements-ncnn.txt")
    expected = next(line.partition("==")[2] for line in requirements.read_text(encoding="utf-8").splitlines()
                    if line.startswith("pnnx=="))
    dist = distribution("pnnx")
    if dist.version != expected:
        msg = f"PNNX {expected} is required; install {requirements}"
        raise ValueError(msg)
    return pnnx_executable(dist)


def graph_tensors(graph: GraphProto) -> Iterator[TensorProto]:
    yield from graph.initializer
    for node in graph.node:
        for attr in node.attribute:
            if attr.HasField("t"):
                yield attr.t
            yield from attr.tensors
            if attr.HasField("g"):
                yield from graph_tensors(attr.g)
            for subgraph in attr.graphs:
                yield from graph_tensors(subgraph)


def external_data_paths(
    model: ModelProto,
    base_dir: Path,
    *,
    external_location: int = EXTERNAL_DATA_LOCATION,
) -> list[Path]:
    resolved_base = base_dir.resolve()
    locations: set[Path] = set()
    for tensor in graph_tensors(model.graph):
        if tensor.data_location != external_location:
            continue
        entry = next((item.value for item in tensor.external_data if item.key == "location"), None)
        if not entry:
            continue
        relative = Path(entry)
        candidate = (resolved_base / relative).resolve()
        if relative.is_absolute() or ".." in relative.parts or not candidate.is_relative_to(resolved_base):
            msg = f"external data path escapes model directory: {entry}"
            raise ValueError(msg)
        if not candidate.is_file():
            msg = f"missing external data file: {candidate}"
            raise ValueError(msg)
        locations.add(relative)
    return sorted(locations)


def stage_onnx_model(
    source: Path,
    model: ModelProto,
    work: Path,
    *,
    external_location: int = EXTERNAL_DATA_LOCATION,
) -> Path:
    model_file = work / "model.onnx"
    shutil.copy2(source, model_file)
    for relative in external_data_paths(model, source.parent, external_location=external_location):
        target = work / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source.parent / relative, target)
    return model_file


def convert(source: Path, ocr_stem: str | None, pnnx: Path) -> None:
    import onnx  # noqa: PLC0415 -- preconverted assets do not require ONNX

    model = onnx.load(source, load_external_data=False)
    shape, shape2 = input_shapes(onnx_shape(model), ocr_stem)
    with tempfile.TemporaryDirectory(prefix=".pnnx-", dir=source.parent) as temporary:
        work = Path(temporary)
        model_file = stage_onnx_model(source, model, work, external_location=onnx.TensorProto.EXTERNAL)
        command = [
            str(pnnx), model_file.name, "fp16=0",
            f"inputshape={shape}".replace(" ", ""),
        ]
        if shape != shape2:
            command.append(f"inputshape2={shape2}".replace(" ", ""))
        subprocess.run(command, cwd=work, check=True)
        parameter, weights = (model_file.with_suffix(suffix) for suffix in NCNN_PAIR)
        if not parameter.is_file() or not weights.is_file() or not parameter.read_bytes().startswith(b"7767517"):
            msg = "PNNX did not produce a valid NCNN parameter file and weight file"
            raise ValueError(msg)
        if ocr_stem is None:
            metadata = {item.key: item.value for item in model.metadata_props}
            sidecar = {"input_shape": shape, "metadata": metadata}
            sidecar_path = model_file.with_suffix(SIDECAR)
            sidecar_path.write_text(json.dumps(sidecar, indent=2) + "\n", encoding="utf-8")
            sidecar_path.replace(source.with_suffix(SIDECAR))
        weights.replace(source.with_suffix(NCNN_PAIR[1]))
        parameter.replace(source.with_suffix(NCNN_PAIR[0]))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dirs", nargs="+", type=Path, help="staged model/ directories")
    args = parser.parse_args()
    try:
        pending = pending_models([root.resolve() for root in args.model_dirs])
        if not pending:
            return
        pnnx = pinned_pnnx()
        for model, ocr_stem in pending:
            try:
                print(f"==> Converting {model}", flush=True)
                convert(model, ocr_stem, pnnx)
            except (ValueError, OSError, subprocess.CalledProcessError) as error:
                msg = f"{model}: {error}"
                raise ValueError(msg) from error
    except (ImportError, ValueError, OSError) as error:
        parser.exit(1, f"error: {error}\nInstall conversion tools with python3 -m pip install -r scripts/requirements-ncnn.txt\n")


if __name__ == "__main__":
    main()
