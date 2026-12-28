#!/usr/bin/env python3
"""One-click APK build from a prepared resource project.

Usage:
    scripts/build_apk.py --profile PATH [--abi arm64-v8a] [--release]

The resource project must already be cloned (by CI or manually) at
<profile-dir>/<resource_id>/. This script does not clone anything.
"""
from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

from agent_runtime_versions import validate_runtime_zip
from build_maafw import backend_for_profile, readelf_for, verify_apk

REPO_ROOT = Path(__file__).resolve().parent.parent
AGENT_CORE_PY = "3.13.15"

ABIS = {
    "arm64-v8a": ("aarch64-linux-android", "aarch64"),
    "x86_64": ("x86_64-linux-android", "x86_64"),
}

PREFERRED_NDK = "29.0.14206865"
ANDROID_PACKAGE = "top.natsuu.mta"
ANDROID_LIBRARY = "maa_tauri_android_lib"


def log(msg: str) -> None:
    print(msg, flush=True)


def die(msg: str) -> None:
    print(f"error: {msg}", file=sys.stderr, flush=True)
    sys.exit(1)


def run(cmd: list[str], **kwargs: object) -> None:
    log(f"==> {' '.join(cmd)}")
    subprocess.run(cmd, check=True, **kwargs)


def read_profile(path: Path) -> tuple[str, list[str]]:
    """Return the resource ID and all runtime bundle templates."""
    with path.open("rb") as f:
        data = tomllib.load(f)
    resource_id: str = data.get("resource_id", "")
    if not resource_id:
        die(f"{path} does not declare resource_id")
    runtimes: list[dict[str, str]] = data.get("agent", {}).get("runtimes", [])
    return resource_id, [runtime["bundle"] for runtime in runtimes]


def pick_ndk(android_home: Path) -> Path:
    ndk_root = android_home / "ndk"
    if not ndk_root.is_dir():
        die(f"no NDK found under {ndk_root}")
    preferred = ndk_root / PREFERRED_NDK
    if preferred.is_dir():
        return preferred
    versions = sorted(p.name for p in ndk_root.iterdir() if p.is_dir())
    if not versions:
        die(f"no NDK versions installed under {ndk_root}")
    chosen = ndk_root / versions[-1]
    log(f"warning: NDK {PREFERRED_NDK} not found; using {chosen.name}")
    return chosen


def detect_build_mode(*, force_release: bool, force_debug: bool) -> str:
    if force_release and force_debug:
        die("--release and --debug are mutually exclusive")
    if force_release:
        return "release"
    if force_debug:
        return "debug"
    result = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "describe", "--exact-match", "--tags"],
        capture_output=True,
        check=False,
    )
    return "release" if result.returncode == 0 else "debug"


def ensure_rust_target(target: str) -> None:
    result = subprocess.run(
        ["rustup", "target", "list", "--installed"],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode == 0 and target in result.stdout.splitlines():
        return
    log(f"==> Installing Rust target {target}…")
    subprocess.run(["rustup", "target", "add", target], check=True)


def build(args: argparse.Namespace) -> None:
    if args.abi not in ABIS:
        die(f"unsupported ABI: {args.abi}")
    rust_target, tauri_target = ABIS[args.abi]
    pin = (REPO_ROOT / ".maafwversion").read_text(encoding="utf-8").strip()
    maafw_version = os.environ.get("MAAFW_VERSION") or pin
    if maafw_version != pin:
        die(f"APK MaaFramework must match the Rust binding pin {pin}; got {maafw_version}")

    profile = args.profile.resolve()
    if not profile.is_file():
        die(f"profile not found: {profile}")
    profile_dir = profile.parent
    backend = backend_for_profile(profile)

    resource_id, bundle_templates = read_profile(profile)
    project_dir = profile_dir / resource_id
    if not project_dir.is_dir():
        die(
            f"resource project not found at {project_dir}\n"
            "       clone it (and its submodules) first, or point --profile at the right place"
        )

    runtime_zips = [profile_dir / template.replace("{abi}", args.abi) for template in bundle_templates]
    runtime_zip = runtime_zips[0] if runtime_zips else None
    args.skip_runtime = args.skip_runtime or args.reuse_runtime_zip
    if args.skip_runtime:
        if not runtime_zips:
            die("--reuse-runtime-zip requires a runtime bundle in the profile")
        for path in runtime_zips:
            if not path.is_file():
                die(f"--reuse-runtime-zip requires an existing runtime ZIP at {path}")
            try:
                validate_runtime_zip(path, args.abi, maafw_version)
            except ValueError as error:
                die(str(error))

    for cmd in ["pnpm", "cargo", "python3", "curl", "unzip"]:
        if not shutil.which(cmd):
            die(f"{cmd} not found in PATH")

    build_mode = detect_build_mode(force_release=args.release, force_debug=args.debug)
    log(f"==> Building {resource_id} ({args.abi}) {build_mode} APK")

    android_home = Path(os.environ.get("ANDROID_HOME", ""))
    if not android_home.is_dir():
        die("ANDROID_HOME is not set or does not exist")
    ndk_dir = pick_ndk(android_home)
    readelf = readelf_for(ndk_dir)
    toolchain = readelf.parent

    ensure_rust_target(rust_target)

    # --- 1/4 MaaFramework ------------------------------------------------------

    log(f"==> [1/4] Building MaaFramework {maafw_version} ({args.abi}, {backend})…")
    build_env = {**os.environ, "ANDROID_NDK_HOME": str(ndk_dir), "MTA_INFERENCE_BACKEND": backend}
    run([
        sys.executable, str(REPO_ROOT / "scripts" / "build_maafw.py"),
        "--abi", args.abi, "--profile", str(profile),
    ], env=build_env)

    if runtime_zips:
        # Gradle uses the upstream copies to verify legacy Agent ZIPs.
        run([str(REPO_ROOT / "scripts" / "fetch-maafw.sh"), args.abi])

    # --- 1.5/4 agent core ------------------------------------------------------

    core_tarball: Path | None = None
    if runtime_zip is not None and not args.use_prebuilt_core and not args.skip_runtime:
        pypi_maafw = maafw_version.removeprefix("v")
        core_work = REPO_ROOT / ".cache" / "agent-core"
        log(f"==> [1.5/4] Building agent core (CPython {args.python_version}, MaaFW {pypi_maafw})…")
        run([
            "python3", str(REPO_ROOT / "scripts" / "build_agent_core.py"),
            "--python-version", args.python_version,
            "--maafw-version", pypi_maafw,
            "--work-dir", str(core_work),
        ])
        core_tarball = core_work / "dist" / f"agent-core-{args.python_version}-{args.abi}.tar.gz"
        if not core_tarball.is_file():
            die(f"agent core tarball not found: {core_tarball}")

    # --- 2/4 agent runtime -------------------------------------------------------

    if not args.skip_runtime and runtime_zip is not None:
        log(f"==> [2/4] Building agent runtime ({args.abi})…")
        run(["python3", str(REPO_ROOT / "scripts" / "prepare-pi.py"), str(project_dir)], env=build_env)
        runtime_cmd = [
            sys.executable, str(REPO_ROOT / "scripts" / "build-agent-runtime.py"),
            "--project-dir", str(project_dir),
            "--out", str(runtime_zip),
            "--abi", args.abi,
        ]
        for pkg in args.exclude:
            runtime_cmd += ["--exclude", pkg]
        for spec in args.require:
            runtime_cmd += ["--require", spec]
        if core_tarball is not None:
            runtime_cmd += ["--core", str(core_tarball)]
        run(runtime_cmd)
    else:
        log(f"==> [2/4] Skipping agent runtime; using {runtime_zip}")

    # --- 3/4 configure -----------------------------------------------------------

    log("==> [3/4] Configuring the Android build…")
    android_gen = REPO_ROOT / "src-tauri" / "gen" / "android"
    (android_gen / "local.properties").write_text(
        f"sdk.dir={android_home}\npi.profile={profile}\n"
    )

    env = {
        **build_env,
        "ANDROID_NDK_HOME": str(ndk_dir),
        "ANDROID_NDK_ROOT": str(ndk_dir),
        "NDK_HOME": str(ndk_dir),
        "AR": str(toolchain / "llvm-ar"),
        "CC_aarch64_linux_android": str(toolchain / "aarch64-linux-android35-clang"),
        "CXX_aarch64_linux_android": str(toolchain / "aarch64-linux-android35-clang++"),
        "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER": str(toolchain / "aarch64-linux-android35-clang"),
        "CC_x86_64_linux_android": str(toolchain / "x86_64-linux-android35-clang"),
        "CXX_x86_64_linux_android": str(toolchain / "x86_64-linux-android35-clang++"),
        "CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER": str(toolchain / "x86_64-linux-android35-clang"),
        "TAURI_ANDROID_PROJECT_PATH": str(android_gen),
        "WRY_ANDROID_PACKAGE": ANDROID_PACKAGE,
        "WRY_ANDROID_LIBRARY": ANDROID_LIBRARY,
    }

    run(["pnpm", "install", "--frozen-lockfile"], cwd=REPO_ROOT, env=env)

    cargo_toml = str(REPO_ROOT / "src-tauri" / "Cargo.toml")
    run(["cargo", "clean", "--manifest-path", cargo_toml, "--package", "maa_tauri_android"], env=env)
    run(["cargo", "check", "--manifest-path", cargo_toml, "--target", rust_target, "--lib"], env=env)

    # --- 4/4 APK -------------------------------------------------------------------

    log("==> [4/4] Building the APK…")
    tauri_cmd = [
        "pnpm", "tauri", "android", "build",
        "--target", tauri_target,
        "--apk",
        "--split-per-abi",
    ]
    if build_mode == "debug":
        tauri_cmd.append("--debug")
    run(tauri_cmd, cwd=REPO_ROOT, env=env)

    apk_dir = android_gen / "app" / "build" / "outputs" / "apk"
    flavor = args.abi.removesuffix("-v8a")
    apks = sorted((apk_dir / flavor / build_mode).glob("*.apk"))
    if not apks:
        die(f"no {flavor} {build_mode} APK found in {apk_dir}")
    for apk in apks:
        verify_apk(apk, args.abi, backend, readelf)
    log("\n==> Done. APKs:")
    for apk in apks:
        log(f"  {apk} ({apk.stat().st_size / 1024 / 1024:.1f} MB)")
    if runtime_zip is not None:
        log(f"==> Agent runtime: {runtime_zip}")


def main() -> None:
    parser = argparse.ArgumentParser(
        description="One-click APK build from a prepared resource project.",
    )
    parser.add_argument(
        "--profile", type=Path, required=True,
        help="Resource profile TOML (defines resource_id and agent bundle)",
    )
    parser.add_argument("--abi", default="arm64-v8a", choices=list(ABIS), help="Target ABI")
    parser.add_argument("--release", action="store_true", help="Force release build")
    parser.add_argument("--debug", action="store_true", help="Force debug build")
    parser.add_argument(
        "--reuse-runtime-zip", action="store_true",
        help="Reuse the agent runtime ZIP referenced by the profile instead of building it",
    )
    parser.add_argument(
        "--skip-runtime", action="store_true",
        help=argparse.SUPPRESS,
    )
    parser.add_argument(
        "--python-version", default=AGENT_CORE_PY,
        help="CPython version for the agent core build (default %(default)s)",
    )
    parser.add_argument(
        "--use-prebuilt-core", action="store_true",
        help="Download the prebuilt agent core instead of compiling from source",
    )
    parser.add_argument("--exclude", action="append", default=[], metavar="PKG", help="Pass to build-agent-runtime.py")
    parser.add_argument("--require", action="append", default=[], metavar="SPEC", help="Pass to build-agent-runtime.py")
    args = parser.parse_args()

    build(args)


if __name__ == "__main__":
    main()
