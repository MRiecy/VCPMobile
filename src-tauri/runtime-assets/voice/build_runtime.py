#!/usr/bin/env python3
"""Verify the committed, hash-locked CPU-only Silero runtime. Never substitutes a full ORT runtime."""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parent
PLUGIN_IOS = ROOT.parents[1] / "plugins/vcp-mobile/ios"
LOCK = json.loads((ROOT / "runtime.lock.json").read_text(encoding="utf-8"))
MODEL = ROOT / "assets/voice/silero_vad.ort"
OPS = ROOT / "required_operators_and_types.config"
IOS_RUNTIME_ARCHIVE = PLUGIN_IOS / "Runtime/libonnxruntime.a"
IOS_XCFRAMEWORK = PLUGIN_IOS / "Runtime/onnxruntime.xcframework"
IOS_ORTOBJC = PLUGIN_IOS / "OrtObjC"
IOS_VENDORED_KEYS = ("iosRuntimeArchiveSha256", "iosXcframeworkTreeSha256", "iosOrtObjcTreeSha256")
# Historical provenance: the vendored artifacts were compiled with these
# minimal-build flags from the locked ORT commit. Kept for build-report.json.
COMMON = [
    "--minimal_build", "--disable_ml_ops", "--disable_rtti",
    "--enable_reduced_operator_type_support", "--enable_lto",
    "--no_kleidiai", "--no_sve", "--skip_tests", "--skip_submodule_sync",
]
DEFINES = [
    "onnxruntime_BUILD_UNIT_TESTS=OFF", "onnxruntime_DISABLE_FLOAT8_TYPES=ON",
    "onnxruntime_DISABLE_FLOAT4_TYPES=ON", "onnxruntime_DISABLE_SPARSE_TENSORS=ON",
    "onnxruntime_DISABLE_OPTIONAL_TYPE=ON",
    "onnxruntime_USE_KLEIDIAI=OFF", "onnxruntime_USE_SVE=OFF",
]


def sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def tree_sha256(root: Path) -> str:
    """Order-independent digest of every file below root (posix relpath + content hash).

    Entries are sorted by their relative posix path string. Sorting Path objects
    directly would be platform-dependent because pathlib comparison normalizes
    case on Windows, which would reorder names like LICENSE vs include/.
    """
    entries = [
        (item.relative_to(root).as_posix(), sha(item))
        for item in root.rglob("*")
        if item.is_file()
    ]
    digest = hashlib.sha256()
    for relpath, filehash in sorted(entries):
        digest.update(relpath.encode())
        digest.update(b"\0")
        digest.update(filehash.encode())
        digest.update(b"\n")
    return digest.hexdigest()


def run(*args: object, cwd: Path | None = None, env: dict | None = None) -> None:
    subprocess.run([str(x) for x in args], cwd=cwd, env=env, check=True)


def download(url: str, target: Path, expected: str) -> Path:
    target.parent.mkdir(parents=True, exist_ok=True)
    if not target.exists():
        temporary = target.with_suffix(target.suffix + ".download")
        with urllib.request.urlopen(url, timeout=120) as source, temporary.open("wb") as out:
            shutil.copyfileobj(source, out)
        if sha(temporary) != expected:
            raise RuntimeError(f"SHA-256 mismatch: {url}")
        temporary.replace(target)
    if sha(target) != expected:
        raise RuntimeError(f"SHA-256 mismatch in cache: {target}")
    return target


def prepare(cache: Path, regenerate: bool = False) -> None:
    """Verify the locked model artifacts; --regenerate-model rebuilds them from the upstream ONNX."""
    for key, path in [("ortModelSha256", MODEL), ("operatorsSha256", OPS)]:
        if key in LOCK and sha(path) != LOCK[key]:
            raise RuntimeError(f"Locked {key} mismatch: {path}")
    if not regenerate:
        return
    original = download(
        f"https://raw.githubusercontent.com/snakers4/silero-vad/{LOCK['sileroCommit']}/src/silero_vad/data/silero_vad_16k_op15.onnx",
        cache / "silero_vad_16k_op15.onnx", LOCK["modelSha256"],
    )
    import onnxruntime as ort
    if ort.__version__ != LOCK["ortVersion"]:
        raise RuntimeError("Install the pinned requirements-build.txt in a build-only venv")
    converted = cache / "converted"
    run(sys.executable, "-m", "onnxruntime.tools.convert_onnx_models_to_ort", original,
        "--output_dir", converted, "--optimization_style", "Fixed",
        "--enable_type_reduction", "--target_platform", "arm")
    candidate = converted / "silero_vad_16k_op15.ort"
    if "ortModelSha256" in LOCK and sha(candidate) != LOCK["ortModelSha256"]:
        # ORT graph serialization may reorder equivalent data between runs.
        # Keep the checked-in, validated artifact intact; never silently repin it.
        raise RuntimeError(f"Converted bytes differ from the locked artifact. Candidate retained at {candidate}; "
                           "review and verify it before explicitly updating the asset and lock.")
    MODEL.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(candidate, MODEL)
    config = (converted / "silero_vad_16k_op15.required_operators_and_types.config").read_text()
    OPS.write_text("# Silero v6.2.2, ORT 1.24.2, Fixed ARM optimizations; generated with type reduction.\n"
                   + "\n".join(line for line in config.splitlines() if not line.startswith("#")) + "\n",
                   encoding="utf-8", newline="\n")


def ios_vendored_hashes() -> dict:
    return {
        "iosRuntimeArchiveSha256": sha(IOS_RUNTIME_ARCHIVE),
        "iosXcframeworkTreeSha256": tree_sha256(IOS_XCFRAMEWORK),
        "iosOrtObjcTreeSha256": tree_sha256(IOS_ORTOBJC),
    }


def ios_report(runtime_source: str, archive: Path, target: Path, vendored: dict) -> dict:
    return {"ortVersion": LOCK["ortVersion"], "ortCommit": LOCK["ortCommit"],
            "target": "iphoneos-arm64", "deploymentTarget": LOCK["iosDeploymentTarget"],
            "modelSha256": sha(MODEL), "operatorsSha256": sha(OPS),
            "runtimeSource": runtime_source,
            "libraryBytes": archive.stat().st_size, "librarySha256": sha(archive),
            "xcframeworkBytes": sum(path.stat().st_size for path in target.rglob("*") if path.is_file()),
            "buildFlags": COMMON + DEFINES, "rustLinkLibraries": ["onnxruntime", "c++", "objc", "Foundation"],
            "vendored": vendored}


def write_ios_report(report: dict) -> None:
    (ROOT / "ios").mkdir(parents=True, exist_ok=True)
    (ROOT / "ios/build-report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


def vendored_ios_report() -> dict:
    """Consume the committed, hash-locked iOS runtime."""
    if not all(LOCK.get(key) for key in IOS_VENDORED_KEYS):
        raise RuntimeError("runtime.lock.json is missing the vendored iOS hashes")
    if not all(path.exists() for path in (IOS_RUNTIME_ARCHIVE, IOS_XCFRAMEWORK, IOS_ORTOBJC)):
        raise RuntimeError("Vendored iOS runtime is not checked out: Runtime/ and OrtObjC/ are committed artifacts")
    if any(IOS_XCFRAMEWORK.rglob("coreml_provider_factory.h")):
        raise RuntimeError("CPU-only framework must not expose CoreML headers to the Objective-C bridge")
    if IOS_RUNTIME_ARCHIVE.read_bytes()[:8] != b"!<arch>\n":
        raise RuntimeError("Rust must link a thin static archive, not a Mach-O dylib/fat container")
    vendored = ios_vendored_hashes()
    mismatched = [key for key in IOS_VENDORED_KEYS if vendored[key] != LOCK[key]]
    if mismatched:
        raise RuntimeError(f"Vendored iOS runtime does not match runtime.lock.json ({', '.join(mismatched)}); "
                           "restore the committed artifacts")
    return ios_report("vendored", IOS_RUNTIME_ARCHIVE, IOS_XCFRAMEWORK, vendored)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=["prepare", "ios"])
    parser.add_argument("--cache-dir", type=Path, default=Path(tempfile.gettempdir()) / "vcpmobile-silero-runtime")
    parser.add_argument("--regenerate-model", action="store_true",
                        help="Rebuild silero_vad.ort and the operator config from the upstream ONNX model")
    args = parser.parse_args()
    cache = args.cache_dir.resolve()
    cache.mkdir(parents=True, exist_ok=True)
    prepare(cache, args.regenerate_model)
    if args.target == "prepare":
        return
    if platform.system() != "Darwin":
        raise RuntimeError("The vendored iOS runtime is consumed by Xcode builds on macOS; "
                           "full runtime fallback is prohibited")
    report = vendored_ios_report()
    write_ios_report(report)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
