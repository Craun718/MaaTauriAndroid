#!/usr/bin/env python3
"""Build and verify single-backend MaaFramework distributions for Android."""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CACHE = ROOT / ".cache" / "maafw-android"
VERSION = (ROOT / ".maafwversion").read_text(encoding="utf-8").strip()
COMMIT = "eef3b7d052259603924e8079a87985ef9e9efbec"
PATCH = ROOT / "scripts" / "maafw" / f"ncnn-only-{VERSION}.patch"
ABIS = {"arm64-v8a": "arm64", "x86_64": "x64"}
BACKENDS = ("onnx", "ncnn")
BACKEND_LIBRARIES = {
    "onnx": {"libonnxruntime.so", "libfastdeploy_ppocr.so"},
    "ncnn": {"libncnn.so"},
}
REQUIRED_LIBRARIES = {
    "libMaaFramework.so", "libMaaUtils.so", "libMaaAndroidNativeControlUnit.so", "libopencv_world4.so",
}
NEEDED = re.compile(r"\(NEEDED\).*?\[([^\]]+)\]")


def backend_for_profile(profile: Path | None) -> str:
    if profile is None:
        return "onnx"
    with profile.open("rb") as source:
        backend = tomllib.load(source).get("inference_backend", "onnx")
    if backend not in BACKENDS:
        msg = f"{profile}: inference_backend must be onnx or ncnn"
        raise ValueError(msg)
    return str(backend)


def ndk_directory() -> Path:
    ndk = os.environ.get("ANDROID_NDK_HOME") or os.environ.get("ANDROID_NDK_ROOT")
    if not ndk and os.environ.get("ANDROID_HOME"):
        ndk = str(Path(os.environ["ANDROID_HOME"], "ndk", "29.0.14206865"))
    if not ndk or not Path(ndk, "build/cmake/android.toolchain.cmake").is_file():
        msg = "Set ANDROID_NDK_HOME to an installed Android NDK"
        raise ValueError(msg)
    return Path(ndk).resolve()


def readelf_for(ndk: Path) -> Path:
    readelf = next((ndk / "toolchains/llvm/prebuilt").glob("*/bin/llvm-readelf"), None)
    if readelf is None:
        msg = f"llvm-readelf is missing from {ndk}"
        raise ValueError(msg)
    return readelf


def run(command: list[str], *, cwd: Path) -> None:
    subprocess.run(command, cwd=cwd, check=True, stdout=sys.stderr)


def verify(directory: Path, backend: str, readelf: Path) -> None:
    libraries = {file.name: file for file in directory.glob("*.so")}
    expected = BACKEND_LIBRARIES[backend]
    forbidden = set().union(*BACKEND_LIBRARIES.values()) - expected
    missing = (REQUIRED_LIBRARIES | expected) - libraries.keys()
    unexpected = libraries.keys() & forbidden
    if missing or unexpected:
        msg = f"{directory}: missing libraries {sorted(missing)}, unexpected libraries {sorted(unexpected)}"
        raise ValueError(msg)
    for library in libraries.values():
        dynamic = subprocess.check_output([readelf, "-d", library], text=True)
        dependencies = set(NEEDED.findall(dynamic))
        if dependencies & forbidden:
            msg = f"{library}: unexpected dependencies {sorted(dependencies & forbidden)}"
            raise ValueError(msg)
        if library.name == "libMaaFramework.so" and not expected <= dependencies:
            msg = f"{library}: missing backend dependencies {sorted(expected - dependencies)}"
            raise ValueError(msg)


def build(abi: str, backend: str, ndk: Path) -> Path:
    if VERSION != "v6.0.0":
        msg = f"Update the MaaFramework source commit and patch for {VERSION}"
        raise ValueError(msg)
    destination = CACHE / VERSION / backend / abi
    destination.parent.mkdir(parents=True, exist_ok=True)
    with (destination.parent / f".{abi}.lock").open("a", encoding="utf-8") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        return build_distribution(destination, abi, backend, ndk)


def build_distribution(destination: Path, abi: str, backend: str, ndk: Path) -> Path:
    stamp = destination / ".build-id"
    fingerprint = hashlib.sha256(
        Path(__file__).read_bytes() + PATCH.read_bytes() + (ndk / "source.properties").read_bytes(),
    ).hexdigest()
    readelf = readelf_for(ndk)
    if stamp.is_file() and stamp.read_text(encoding="utf-8").strip() == fingerprint:
        verify(destination, backend, readelf)
        return destination

    with tempfile.TemporaryDirectory(prefix=".build-", dir=destination.parent) as temporary:
        work = Path(temporary)
        source = work / "src"
        run(["git", "clone", "--depth", "1", "--branch", VERSION,
             "https://github.com/MaaXYZ/MaaFramework.git", str(source)], cwd=work)
        if subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True).strip() != COMMIT:
            msg = f"MaaFramework {VERSION} does not match {COMMIT}"
            raise ValueError(msg)
        run(["git", "submodule", "update", "--init", "--recursive", "--depth", "1",
             "source/MaaUtils", "3rdparty/EmulatorExtras"], cwd=source)
        run(["git", "apply", str(PATCH)], cwd=source)
        triplet = f"{ABIS[abi]}-android"
        run([sys.executable, "tools/maadeps-download.py", triplet], cwd=source)
        enabled = "ON" if backend == "ncnn" else "OFF"
        build_dir = work / "build"
        install = work / "install"
        run([
            "cmake", "-S", str(source), "-B", str(build_dir), "-G", "Ninja",
            f"-DCMAKE_TOOLCHAIN_FILE={ndk / 'build/cmake/android.toolchain.cmake'}",
            f"-DANDROID_ABI={abi}", "-DANDROID_PLATFORM=android-23",
            f"-DMAADEPS_TRIPLET=maa-{triplet}", "-DCMAKE_BUILD_TYPE=Release",
            f"-DMAA_HASH_VERSION={VERSION}", "-DWITH_IOS_CONTROLLER=OFF", f"-DWITH_NCNN={enabled}",
            f"-DMAA_NCNN_ONLY={enabled}",
        ], cwd=work)
        run(["cmake", "--build", str(build_dir)], cwd=work)
        run(["cmake", "--install", str(build_dir), "--prefix", str(install)], cwd=work)

        staged = work / "distribution"
        staged.mkdir()
        excluded = set().union(*BACKEND_LIBRARIES.values()) - BACKEND_LIBRARIES[backend]
        for library in (install / "bin").glob("*.so"):
            if library.name not in excluded:
                shutil.copy2(library, staged)
        verify(staged, backend, readelf)
        (staged / ".maafw-version").write_text(f"{VERSION}\n", encoding="utf-8")
        (staged / ".inference-backend").write_text(f"{backend}\n", encoding="utf-8")
        (staged / ".build-id").write_text(f"{fingerprint}\n", encoding="utf-8")
        if destination.exists():
            shutil.rmtree(destination)
        staged.rename(destination)
    return destination


def verify_apk(apk: Path, abi: str, backend: str, readelf: Path) -> None:
    with zipfile.ZipFile(apk) as archive, tempfile.TemporaryDirectory() as temporary:
        directory = Path(temporary)
        for entry in archive.infolist():
            name = Path(entry.filename)
            if name.parent == Path("lib", abi) and name.suffix == ".so":
                (directory / name.name).write_bytes(archive.read(entry))
        verify(directory, backend, readelf)


def prepare(abi: str, backend: str, ndk: Path, profile: Path | None) -> Path:
    if profile is None:
        return build(abi, backend, ndk)
    with profile.open("rb") as source:
        custom_dir = tomllib.load(source).get("maa_dir")
    if custom_dir is None:
        return build(abi, backend, ndk)
    if not isinstance(custom_dir, str) or not custom_dir:
        msg = f"{profile}: maa_dir must be a nonempty path"
        raise ValueError(msg)
    directory = ROOT / custom_dir / abi
    for name, expected in ((".maafw-version", VERSION), (".inference-backend", backend)):
        marker = directory / name
        if not marker.is_file() or marker.read_text(encoding="utf-8").strip() != expected:
            msg = f"{marker} must contain {expected}"
            raise ValueError(msg)
    verify(directory, backend, readelf_for(ndk))
    return directory


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--abi", choices=ABIS, default="arm64-v8a")
    options = parser.add_mutually_exclusive_group()
    options.add_argument("--profile", type=Path)
    options.add_argument("--backend", choices=BACKENDS)
    parser.add_argument("--print-backend", action="store_true")
    parser.add_argument("--verify-apk", type=Path)
    args = parser.parse_args()
    try:
        backend = args.backend or backend_for_profile(args.profile)
        if args.print_backend:
            print(backend)
        elif args.verify_apk:
            verify_apk(args.verify_apk, args.abi, backend, readelf_for(ndk_directory()))
        else:
            ndk = ndk_directory()
            print(prepare(args.abi, backend, ndk, args.profile))
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"error: {error}\n")


if __name__ == "__main__":
    main()
