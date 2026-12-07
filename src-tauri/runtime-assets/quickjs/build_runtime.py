#!/usr/bin/env python3
"""Build and verify hash-locked precompiled QuickJS-NG static archives for VCP Mobile."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parent
LOCK_PATH = ROOT / "runtime.lock.json"
LICENSE_PATH = ROOT / "LICENSE"
BRIDGE_H = ROOT / "native/vcp_qjs_bridge.h"
BRIDGE_C = ROOT / "native/vcp_qjs_bridge.c"

TARGET_MAP = {
    "windows": "x86_64-pc-windows-msvc",
    "android": "aarch64-linux-android",
    "linux": "x86_64-unknown-linux-gnu",
    "ios": "aarch64-apple-ios",
}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def load_lock() -> dict:
    return json.loads(LOCK_PATH.read_text(encoding="utf-8"))


def save_lock(lock: dict) -> None:
    LOCK_PATH.write_text(json.dumps(lock, indent=2) + "\n", encoding="utf-8", newline="\n")


def run_cmd(cmd: list[str], cwd: Path | None = None, env: dict | None = None) -> None:
    subprocess.run(cmd, cwd=str(cwd) if cwd else None, env=env, check=True)


def verify_source_inputs(lock: dict, update_lock: bool = False) -> None:
    if not LICENSE_PATH.exists():
        raise RuntimeError(f"Missing QuickJS LICENSE at {LICENSE_PATH}")
    if sha256_file(LICENSE_PATH) != lock["licenseSha256"]:
        raise RuntimeError("QuickJS LICENSE SHA-256 mismatch against runtime.lock.json")

    h_sha = sha256_file(BRIDGE_H)
    c_sha = sha256_file(BRIDGE_C)
    if update_lock:
        lock["bridgeHSha256"] = h_sha
        lock["bridgeCSha256"] = c_sha
    else:
        if h_sha != lock["bridgeHSha256"]:
            raise RuntimeError(f"vcp_qjs_bridge.h SHA-256 mismatch ({h_sha} != {lock['bridgeHSha256']})")
        if c_sha != lock["bridgeCSha256"]:
            raise RuntimeError(f"vcp_qjs_bridge.c SHA-256 mismatch ({c_sha} != {lock['bridgeCSha256']})")


def prepare_amalgam_sources(lock: dict, cache_dir: Path) -> Path:
    cache_dir.mkdir(parents=True, exist_ok=True)
    zip_path = cache_dir / f"quickjs-amalgam-{lock['quickjsNgTag']}.zip"
    if not zip_path.exists():
        tmp = zip_path.with_suffix(".zip.download")
        with urllib.request.urlopen(lock["amalgamZipUrl"], timeout=120) as resp, tmp.open("wb") as out:
            shutil.copyfileobj(resp, out)
        if sha256_file(tmp) != lock["amalgamZipSha256"]:
            raise RuntimeError(f"Downloaded quickjs-amalgam.zip SHA-256 mismatch: {lock['amalgamZipUrl']}")
        tmp.replace(zip_path)

    if sha256_file(zip_path) != lock["amalgamZipSha256"]:
        raise RuntimeError(f"Cached quickjs-amalgam.zip SHA-256 mismatch: {zip_path}")

    extract_dir = cache_dir / f"src-{lock['quickjsNgTag']}"
    amalgam_c = extract_dir / "quickjs-amalgam.c"
    quickjs_h = extract_dir / "quickjs.h"
    if not (amalgam_c.exists() and quickjs_h.exists()):
        if extract_dir.exists():
            shutil.rmtree(extract_dir)
        extract_dir.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(zip_path, "r") as zf:
            zf.extractall(extract_dir)

    if sha256_file(amalgam_c) != lock["amalgamCSha256"]:
        raise RuntimeError("Extracted quickjs-amalgam.c SHA-256 mismatch")
    if sha256_file(quickjs_h) != lock["quickjsHSha256"]:
        raise RuntimeError("Extracted quickjs.h SHA-256 mismatch")
    return extract_dir


def resolve_msvc_env() -> dict[str, str]:
    env = os.environ.copy()
    if env.get("INCLUDE") and env.get("LIB") and shutil.which("cl.exe", path=env.get("PATH")):
        return env

    vswhere = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / (
        r"Microsoft Visual Studio\Installer\vswhere.exe"
    )
    if not vswhere.exists():
        raise RuntimeError("vswhere.exe not found; run inside Visual Studio x64 Native Tools prompt")

    install_dir = subprocess.check_output(
        [
            str(vswhere),
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
        ],
        text=True,
    ).strip()
    vcvars = Path(install_dir) / r"VC\Auxiliary\Build\vcvars64.bat"
    if not vcvars.exists():
        raise RuntimeError(f"vcvars64.bat not found at {vcvars}")

    dumped = subprocess.check_output(
        f'call "{vcvars}" >nul && set',
        shell=True,
        text=True,
    )
    loaded: dict[str, str] = {}
    for line in dumped.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            if k:
                loaded[k] = v
    return loaded


def build_windows(src_dir: Path, out_lib: Path) -> None:
    if platform.system() != "Windows":
        raise RuntimeError("Windows MSVC archive can only be built on Windows")
    env = resolve_msvc_env()
    out_lib.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="vcp-qjs-win-") as tmp:
        work = Path(tmp)
        amalgam_obj = work / "quickjs-amalgam.obj"
        bridge_obj = work / "vcp_qjs_bridge.obj"
        common_flags = [
            "/nologo",
            "/c",
            "/O2",
            "/Gy",
            "/MD",
            "/utf-8",
            "/std:c11",
            "/experimental:c11atomics",
            "/Brepro",
            "/DNDEBUG",
            "/D_CRT_SECURE_NO_WARNINGS",
            "/DQUICKJS_NG_BUILD",
            f"/I{src_dir}",
            f"/I{BRIDGE_H.parent}",
        ]
        run_cmd(["cl.exe", *common_flags, str(src_dir / "quickjs-amalgam.c"), f"/Fo{amalgam_obj}"], env=env)
        run_cmd(["cl.exe", *common_flags, "/W3", str(BRIDGE_C), f"/Fo{bridge_obj}"], env=env)
        if out_lib.exists():
            out_lib.unlink()
        run_cmd(
            ["lib.exe", "/nologo", "/BREPRO", f"/OUT:{out_lib}", str(amalgam_obj), str(bridge_obj)],
            env=env,
        )


def resolve_android_ndk(expected_version: str) -> Path:
    candidates: list[Path] = []
    for var in ("NDK_HOME", "ANDROID_NDK_HOME", "ANDROID_NDK_ROOT"):
        val = os.environ.get(var)
        if val:
            candidates.append(Path(val))
    for sdk_var in ("ANDROID_SDK_ROOT", "ANDROID_HOME"):
        val = os.environ.get(sdk_var)
        if val:
            candidates.append(Path(val) / "ndk" / expected_version)
    local_app_data = os.environ.get("LOCALAPPDATA")
    if local_app_data:
        candidates.append(Path(local_app_data) / "Android" / "Sdk" / "ndk" / expected_version)

    for candidate in candidates:
        if candidate.exists():
            return candidate
    raise RuntimeError(
        f"Android NDK {expected_version} not found; set NDK_HOME or ANDROID_SDK_ROOT"
    )


def build_android(lock: dict, src_dir: Path, out_lib: Path) -> None:
    ndk_dir = resolve_android_ndk(lock["androidNdk"])
    prebuilt_root = ndk_dir / "toolchains" / "llvm" / "prebuilt"
    host_dirs = [p for p in prebuilt_root.iterdir() if p.is_dir()] if prebuilt_root.exists() else []
    if not host_dirs:
        raise RuntimeError(f"No LLVM prebuilt host toolchain found under {prebuilt_root}")
    bin_dir = host_dirs[0] / "bin"
    api = lock["androidApi"]
    is_win = platform.system() == "Windows"
    clang_bin = bin_dir / (f"aarch64-linux-android{api}-clang.cmd" if is_win else f"aarch64-linux-android{api}-clang")
    if not clang_bin.exists() and is_win:
        clang_bin = bin_dir / f"aarch64-linux-android{api}-clang.exe"
    ar_bin = bin_dir / ("llvm-ar.exe" if is_win else "llvm-ar")
    if not clang_bin.exists() or not ar_bin.exists():
        raise RuntimeError(f"Missing Android NDK clang/llvm-ar in {bin_dir}")

    out_lib.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="vcp-qjs-android-") as tmp:
        work = Path(tmp)
        amalgam_obj = work / "quickjs-amalgam.o"
        bridge_obj = work / "vcp_qjs_bridge.o"
        common_flags = [
            "-c",
            "-O3",
            "-ffunction-sections",
            "-fdata-sections",
            "-fPIC",
            "-fno-strict-aliasing",
            "-std=gnu11",
            "-DNDEBUG",
            "-DQUICKJS_NG_BUILD",
            f"-I{src_dir}",
            f"-I{BRIDGE_H.parent}",
        ]
        run_cmd([str(clang_bin), *common_flags, "-w", str(src_dir / "quickjs-amalgam.c"), "-o", str(amalgam_obj)])
        run_cmd([str(clang_bin), *common_flags, "-Wall", "-Wextra", str(BRIDGE_C), "-o", str(bridge_obj)])
        if out_lib.exists():
            out_lib.unlink()
        run_cmd([str(ar_bin), "rcD", str(out_lib), str(amalgam_obj), str(bridge_obj)])


def build_linux(src_dir: Path, out_lib: Path) -> None:
    if platform.system() != "Linux":
        raise RuntimeError("Linux x86_64 archive must be built on Linux (or inside WSL)")
    cc = shutil.which("gcc") or shutil.which("clang")
    ar = shutil.which("ar") or shutil.which("llvm-ar")
    if not cc or not ar:
        raise RuntimeError("Missing gcc/clang or ar on Linux host")

    out_lib.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="vcp-qjs-linux-") as tmp:
        work = Path(tmp)
        amalgam_obj = work / "quickjs-amalgam.o"
        bridge_obj = work / "vcp_qjs_bridge.o"
        common_flags = [
            "-c",
            "-O3",
            "-ffunction-sections",
            "-fdata-sections",
            "-fPIC",
            "-fno-strict-aliasing",
            "-std=gnu11",
            "-DNDEBUG",
            "-DQUICKJS_NG_BUILD",
            f"-I{src_dir}",
            f"-I{BRIDGE_H.parent}",
        ]
        run_cmd([cc, *common_flags, "-w", str(src_dir / "quickjs-amalgam.c"), "-o", str(amalgam_obj)])
        run_cmd([cc, *common_flags, "-Wall", "-Wextra", str(BRIDGE_C), "-o", str(bridge_obj)])
        if out_lib.exists():
            out_lib.unlink()
        run_cmd([ar, "rcD", str(out_lib), str(amalgam_obj), str(bridge_obj)])


def build_ios(lock: dict, src_dir: Path, out_lib: Path) -> None:
    if platform.system() != "Darwin":
        raise RuntimeError("iOS arm64 archive must be built on macOS with Xcode iphoneos SDK")
    min_ios = lock["iosDeploymentTarget"]
    out_lib.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="vcp-qjs-ios-") as tmp:
        work = Path(tmp)
        amalgam_obj = work / "quickjs-amalgam.o"
        bridge_obj = work / "vcp_qjs_bridge.o"
        common_flags = [
            "xcrun",
            "--sdk",
            "iphoneos",
            "clang",
            "-arch",
            "arm64",
            f"-miphoneos-version-min={min_ios}",
            "-c",
            "-O3",
            "-ffunction-sections",
            "-fdata-sections",
            "-fPIC",
            "-fno-strict-aliasing",
            "-std=gnu11",
            "-DNDEBUG",
            "-DQUICKJS_NG_BUILD",
            f"-I{src_dir}",
            f"-I{BRIDGE_H.parent}",
        ]
        run_cmd([*common_flags, "-w", str(src_dir / "quickjs-amalgam.c"), "-o", str(amalgam_obj)])
        run_cmd([*common_flags, "-Wall", "-Wextra", str(BRIDGE_C), "-o", str(bridge_obj)])
        if out_lib.exists():
            out_lib.unlink()
        run_cmd(
            [
                "xcrun",
                "--sdk",
                "iphoneos",
                "libtool",
                "-static",
                "-D",
                "-no_warning_for_no_symbols",
                "-o",
                str(out_lib),
                str(amalgam_obj),
                str(bridge_obj),
            ]
        )
    if out_lib.read_bytes()[:8] != b"!<arch>\n":
        raise RuntimeError("iOS static archive must be a thin '!<arch>' archive, not a fat container")


def verify_target(lock: dict, target_triple: str) -> dict:
    verify_source_inputs(lock, update_lock=False)
    entry = lock["artifacts"].get(target_triple)
    if not entry:
        raise RuntimeError(f"Unknown target triple in runtime.lock.json: {target_triple}")
    archive_path = ROOT / entry["path"]
    expected_sha = entry.get("sha256", "")
    if not expected_sha:
        raise RuntimeError(
            f"runtime.lock.json has no locked sha256 for {target_triple}; "
            f"build or download the precompiled archive first"
        )
    if not archive_path.exists():
        raise RuntimeError(f"Precompiled QuickJS archive missing: {archive_path}")
    header = archive_path.read_bytes()[:8]
    if header != b"!<arch>\n":
        raise RuntimeError(f"Invalid static archive magic header in {archive_path}: {header!r}")
    actual_sha = sha256_file(archive_path)
    if actual_sha != expected_sha:
        raise RuntimeError(
            f"Precompiled QuickJS archive SHA-256 mismatch for {target_triple}: "
            f"{actual_sha} != {expected_sha}"
        )
    return {
        "quickjsNgVersion": lock["quickjsNgVersion"],
        "target": target_triple,
        "archivePath": entry["path"],
        "libraryBytes": archive_path.stat().st_size,
        "librarySha256": actual_sha,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)

    build_p = sub.add_parser("build", help="Compile a prebuilt static archive for a target")
    build_p.add_argument("platform", choices=sorted(TARGET_MAP.keys()))
    build_p.add_argument(
        "--cache-dir",
        type=Path,
        default=Path(tempfile.gettempdir()) / "vcpmobile-quickjs-cache",
    )
    build_p.add_argument(
        "--update-lock",
        action="store_true",
        help="Write the resulting archive SHA-256 into runtime.lock.json",
    )

    verify_p = sub.add_parser("verify", help="Verify a committed precompiled archive against runtime.lock.json")
    verify_p.add_argument("platform", choices=sorted(TARGET_MAP.keys()))

    ios_p = sub.add_parser(
        "ios",
        help="Verify committed iOS archive when locked, or compile and lock it on macOS when unvendored",
    )
    ios_p.add_argument(
        "--cache-dir",
        type=Path,
        default=Path(tempfile.gettempdir()) / "vcpmobile-quickjs-cache",
    )

    args = parser.parse_args()
    lock = load_lock()

    if args.action == "ios":
        triple = TARGET_MAP["ios"]
        entry = lock["artifacts"][triple]
        out_lib = ROOT / entry["path"]
        report_dir = ROOT / "ios"
        report_dir.mkdir(parents=True, exist_ok=True)
        if entry.get("sha256") and out_lib.exists():
            report = verify_target(lock, triple)
            report["runtimeSource"] = "vendored"
        else:
            verify_source_inputs(lock, update_lock=False)
            src_dir = prepare_amalgam_sources(lock, args.cache_dir.resolve())
            build_ios(lock, src_dir, out_lib)
            digest = sha256_file(out_lib)
            entry["sha256"] = digest
            save_lock(lock)
            report = {
                "quickjsNgVersion": lock["quickjsNgVersion"],
                "target": triple,
                "archivePath": entry["path"],
                "runtimeSource": "built",
                "libraryBytes": out_lib.stat().st_size,
                "librarySha256": digest,
            }
        (report_dir / "build-report.json").write_text(
            json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n"
        )
        print(json.dumps(report, indent=2))
        return

    triple = TARGET_MAP[args.platform]
    entry = lock["artifacts"][triple]
    out_lib = ROOT / entry["path"]

    if args.action == "verify":
        report = verify_target(lock, triple)
        report["runtimeSource"] = "vendored"
        if args.platform == "ios":
            report_dir = ROOT / "ios"
            report_dir.mkdir(parents=True, exist_ok=True)
            (report_dir / "build-report.json").write_text(
                json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n"
            )
        print(json.dumps(report, indent=2))
        return

    verify_source_inputs(lock, update_lock=args.update_lock)
    src_dir = prepare_amalgam_sources(lock, args.cache_dir.resolve())

    if args.platform == "windows":
        build_windows(src_dir, out_lib)
    elif args.platform == "android":
        build_android(lock, src_dir, out_lib)
    elif args.platform == "linux":
        build_linux(src_dir, out_lib)
    elif args.platform == "ios":
        build_ios(lock, src_dir, out_lib)

    digest = sha256_file(out_lib)
    if args.update_lock:
        entry["sha256"] = digest
        save_lock(lock)
    elif entry.get("sha256") and entry["sha256"] != digest:
        raise RuntimeError(
            f"Built archive SHA-256 ({digest}) differs from locked SHA-256 ({entry['sha256']}); "
            f"pass --update-lock to explicitly update runtime.lock.json"
        )

    result = {
        "quickjsNgVersion": lock["quickjsNgVersion"],
        "target": triple,
        "archivePath": entry["path"],
        "libraryBytes": out_lib.stat().st_size,
        "librarySha256": digest,
    }
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
