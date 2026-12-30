#!/usr/bin/env python3
"""Version and package releases with stdlib only; never modifies a remote repository."""
import argparse
import ctypes
import gzip
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[2]
TARGETS = (
    "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin", "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc",
)
COMPONENTS = ("restai", "restai-embed", "restai-client-embed")
VERSION_RE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\Z")


def checked_version(version):
    if not VERSION_RE.fullmatch(version):
        raise ValueError("release version must be numeric MAJOR.MINOR.PATCH")
    return version


def release_version(base, run_number):
    checked_version(base)
    if run_number < 1:
        raise ValueError("run number must be positive")
    major, minor, patch = map(int, base.split("."))
    return f"{major}.{minor}.{patch + run_number}"


def stamp_version(root, version):
    """Stamp the ephemeral checkout only; keep path dependencies and lockfile consistent."""
    checked_version(version)
    workspace = tomllib.loads((root / "Cargo.toml").read_text())
    updates, packages = {}, set()
    for member in workspace["workspace"]["members"]:
        path = root / member / "Cargo.toml"
        text = path.read_text()
        package = tomllib.loads(text)["package"]
        packages.add(package["name"])
        text, count = re.subn(r'(?m)^(version\s*=\s*)"[^"\n]+"', lambda m: f'{m[1]}"{version}"', text, count=1)
        if count != 1:
            raise ValueError(f"missing package version: {path}")
        updates[path] = text
    lock = (root / "Cargo.lock").read_text()
    for name in packages:
        pattern = rf'(\[\[package\]\]\nname = "{re.escape(name)}"\nversion = ")[^"\n]+(")'
        lock, count = re.subn(pattern, lambda m: f'{m[1]}{version}{m[2]}', lock)
        if count != 1:
            raise ValueError(f"expected one local lock entry for {name}")
    updates[root / "Cargo.lock"] = lock
    binding = root / "src/client_embed/bindings/js/package.json"
    if binding.is_file():
        data = json.loads(binding.read_text())
        data["version"] = version
        updates[binding] = json.dumps(data, ensure_ascii=False, indent=2) + "\n"
    # Validate everything before writing any files.
    for path, text in updates.items():
        path.write_text(text)


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def extension(target):
    return ".zip" if "windows" in target else ".tar.gz"


def asset_name(component, version, target):
    return f"{component}-v{checked_version(version)}-{target}{extension(target)}"


def native_libraries(target):
    if target not in TARGETS:
        raise ValueError(f"unsupported native release target: {target}")
    if "windows" in target:
        return ("restai_client_embed_ffi.dll", "restai_client_embed_ffi.lib", "restai_client_embed_ffi.dll.lib")
    suffix = ".dylib" if "apple" in target else ".so"
    return (f"librestai_client_embed_ffi{suffix}", "librestai_client_embed_ffi.a")


def archive(output, files):
    """A deterministic, single-root archive; reject unsafe paths and symlink inputs."""
    output.parent.mkdir(parents=True, exist_ok=True)
    entries = []
    for name, source in sorted(files.items()):
        if PurePosixPath(name).is_absolute() or ".." in PurePosixPath(name).parts or "\\" in name:
            raise ValueError(f"unsafe archive name: {name}")
        if isinstance(source, Path):
            if source.is_symlink() or not source.is_file():
                raise ValueError(f"missing/unsafe archive input: {source}")
            data, mode = source.read_bytes(), 0o755 if source.stat().st_mode & 0o111 else 0o644
        else:
            data, mode = source, 0o644
        entries.append((name, data, mode))
    if output.name.endswith(".zip"):
        with zipfile.ZipFile(output, "w", compression=zipfile.ZIP_DEFLATED) as zipped:
            for name, data, mode in entries:
                item = zipfile.ZipInfo(name, (1980, 1, 1, 0, 0, 0))
                item.external_attr = (0o100000 | mode) << 16
                zipped.writestr(item, data, compress_type=zipfile.ZIP_DEFLATED)
    else:
        with output.open("wb") as file, gzip.GzipFile(filename="", mode="wb", fileobj=file, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w") as packed:
                for name, data, mode in entries:
                    item = tarfile.TarInfo(name)
                    item.size, item.mode, item.mtime = len(data), mode, 0
                    packed.addfile(item, io.BytesIO(data))
    output.with_name(output.name + ".sha256").write_text(f"{digest(output)}  {output.name}\n")
    return output


def build_info(root, version, target, component):
    commit = os.environ.get("GITHUB_SHA") or subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    compiler = subprocess.check_output(["rustc", "-Vv"], text=True)
    return (json.dumps({"version": version, "tag": f"v{version}", "commit": commit, "target": target,
                        "component": component, "rustc": compiler,
                        "run_id": os.environ.get("GITHUB_RUN_ID"), "run_number": os.environ.get("GITHUB_RUN_NUMBER")}, indent=2) + "\n").encode()


def native_link_dependencies(root, target, messages):
    """Package the target's Cargo-reported native archives, never host artifacts."""
    target_build = (root / "target" / target / "release/build").resolve()
    libraries = {}
    finished = False
    with messages.open(encoding="utf-8") as source:
        for line in source:
            if not line.strip():
                continue
            message = json.loads(line)
            if message.get("reason") == "build-finished":
                finished = message.get("success") is True
            if message.get("reason") != "build-script-executed":
                continue
            # With --target, target build scripts use this target's OUT_DIR;
            # proc-macro/host build scripts live under target/release instead.
            if not Path(message["out_dir"]).resolve().is_relative_to(target_build):
                continue
            for value in message.get("linked_paths", []):
                kind, separator, directory = value.partition("=")
                if separator and kind not in ("native", "all"):
                    continue
                directory = Path(directory if separator else value)
                if not directory.is_absolute():
                    directory = root / directory
                if not directory.is_dir():
                    raise ValueError(f"missing Cargo native link directory: {directory}")
                for library in sorted(directory.iterdir()):
                    if library.suffix.lower() not in (".lib", ".a"):
                        continue
                    if library.is_symlink() or not library.is_file():
                        raise ValueError(f"unsafe native link library: {library}")
                    # Windows library lookups are case-insensitive. Do not let
                    # flattening mix architectures or conflicting libraries.
                    key = library.name.casefold() if "windows" in target else library.name
                    previous = libraries.get(key)
                    if previous and digest(previous) != digest(library):
                        raise ValueError(f"conflicting native link library: {library.name}")
                    libraries.setdefault(key, library)
    if not finished:
        raise ValueError("native packaging requires successful Cargo build messages")
    return sorted(libraries.values(), key=lambda path: path.name)


def embed_link_command(sdk, source, probe, target):
    """Only archive-relative dependencies; no build-tree/registry search paths."""
    return ["rustc", "--edition=2024", "--target", target, str(source),
            "-C", "lto=thin", "-C", "opt-level=3",
            "--extern", f"restai_embed={sdk / 'lib/librestai_embed.rlib'}",
            "-L", f"dependency={sdk / 'lib/deps'}",
            "-L", f"native={sdk / 'lib/native'}", "-o", str(probe)]


def package_native(root, output, version, target, build_messages=None):
    native_libraries(target)
    build = root / "target" / target / "release"
    native_dependencies = native_link_dependencies(
        root, target, build_messages or root / "target/release-build.jsonl")
    names = []
    for component in COMPONENTS:
        name = asset_name(component, version, target)
        prefix = name.removesuffix(extension(target))
        files = {f"{prefix}/LICENSE": root / "LICENSE",
                 f"{prefix}/build-info.json": build_info(root, version, target, component)}
        if component == "restai":
            binary = "restai.exe" if "windows" in target else "restai"
            files[f"{prefix}/{binary}"] = build / binary
            files[f"{prefix}/restai.toml"] = root / "restai.toml"
            files[f"{prefix}/README.md"] = root / "README.md"
        elif component == "restai-client-embed":
            files[f"{prefix}/include/restai_client_embed.h"] = root / "src/client_embed/ffi/include/restai_client_embed.h"
            files[f"{prefix}/README.md"] = root / "src/client_embed/README.md"
            for library in native_libraries(target):
                files[f"{prefix}/lib/{library}"] = build / library
            for path in (root / "src/client_embed/bindings").rglob("*"):
                if path.is_file() and not path.name.endswith(".log"):
                    files[f"{prefix}/bindings/{path.relative_to(root / 'src/client_embed/bindings').as_posix()}"] = path
        else:
            files[f"{prefix}/lib/librestai_embed.rlib"] = build / "librestai_embed.rlib"
            dependencies = sorted((build / "deps").glob("*.rlib")) + sorted((build / "deps").glob("*.rmeta"))
            if not dependencies:
                raise ValueError("missing compiled Rust Embed dependencies")
            for path in dependencies:
                files[f"{prefix}/lib/deps/{path.name}"] = path
            # rustc also resolves proc-macro crates referenced by dependency metadata.
            # With --target these are emitted in the host release/deps directory.
            for host_deps in (build / "deps", root / "target/release/deps"):
                for suffix in ("*.dylib", "*.so", "*.dll"):
                    for path in sorted(host_deps.glob(suffix)):
                        files[f"{prefix}/lib/deps/{path.name}"] = path
            for library in native_dependencies:
                files[f"{prefix}/lib/native/{library.name}"] = library
            files[f"{prefix}/README.md"] = root / "src/embed/README.md"
            files[f"{prefix}/RUST-SDK.txt"] = (
                "These are compiler-, target- and feature-specific Rust rlibs, NOT a C ABI.\n"
                "The build-info.json records rustc -Vv; all features are enabled.\n"
                "Link these prebuilt rlibs with -C lto=thin -C opt-level=3,\n"
                "-L dependency=<SDK>/lib/deps and -L native=<SDK>/lib/native.\n"
                "Native archives come from this target's Cargo build-script link paths.\n"
                "For normal Cargo integration use the matching restai-sdk source archive.\n"
                "The separate restai-client-embed archive has the stable C ABI, not a gateway HTTP ABI.\n"
            ).encode()
        names.append(archive(output / name, files))
    return names


def package_wasm(root, output, version):
    name = asset_name("restai-client-embed", version, "wasm32-unknown-unknown")
    prefix = name.removesuffix(".tar.gz")
    files = {f"{prefix}/LICENSE": root / "LICENSE", f"{prefix}/README.md": root / "src/client_embed/README.md",
             f"{prefix}/build-info.json": build_info(root, version, "wasm32-unknown-unknown", "restai-client-embed")}
    for flavor, base in (("baseline", root / "target/client_embed/release"), ("simd", root / "target/client_embed/release/simd")):
        for host in ("node", "web"):
            for required in ("restai_client_embed.js", "restai_client_embed_bg.wasm", "restai_client_embed.d.ts"):
                if not (base / host / required).is_file():
                    raise ValueError(f"missing {flavor}/{host}/{required}")
            for path in (base / host).iterdir():
                if path.is_file():
                    files[f"{prefix}/{flavor}/{host}/{path.name}"] = path
            files[f"{prefix}/{flavor}/{host}/package.json"] = json.dumps({"type": "commonjs" if host == "node" else "module"}).encode()
    for path in (root / "src/client_embed/bindings/js").iterdir():
        if path.is_file():
            files[f"{prefix}/bindings/js/{path.name}"] = path
    return archive(output / name, files)


def package_source(root, output, version):
    name = asset_name("restai-sdk", version, "source")
    prefix = name.removesuffix(".tar.gz")
    # Tracked files only: never include .env, local accounting state, target or untracked secrets.
    tracked = subprocess.check_output(["git", "ls-files", "-z", "--", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "LICENSE", "README.md", "restai.toml", ".gitattributes", ".github", "src", "vendor"], cwd=root).decode().split("\0")
    files = {}
    for relative in filter(None, tracked):
        if relative.endswith(".orig"):
            continue
        files[f"{prefix}/{relative}"] = root / relative
    for required in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".gitattributes", ".github/ci/check_shared_boundaries.py",
                     "src/embed/Cargo.toml", "src/gateway_runtime/Cargo.toml", "src/kernel/Cargo.toml",
                     "vendor/README.md", "vendor/rquickjs-provenance.json",
                     "vendor/rquickjs-core/Cargo.toml", "vendor/rquickjs-core/LICENSE",
                     "vendor/rquickjs-sys/Cargo.toml", "vendor/rquickjs-sys/LICENSE",
                     "vendor/rquickjs-sys/build.rs", "vendor/rquickjs-sys/quickjs/quickjs.c",
                     "vendor/rquickjs-sys/quickjs/LICENSE"):
        if f"{prefix}/{required}" not in files:
            raise ValueError(f"source SDK missing {required}")
    files[f"{prefix}/build-info.json"] = build_info(root, version, "source", "restai-sdk")
    return archive(output / name, files)


def asset_specs(version):
    specs = {asset_name(c, version, t): (c, t) for t in TARGETS for c in COMPONENTS}
    for component, target in (("restai-client-embed", "wasm32-unknown-unknown"), ("restai-sdk", "source")):
        specs[asset_name(component, version, target)] = (component, target)
    return specs


def expected_assets(version):
    return sorted(asset_specs(version))


def archive_metadata(path):
    prefix = path.name.removesuffix(extension("windows" if path.suffix == ".zip" else "unix"))
    member = prefix + "/build-info.json"
    if path.suffix == ".zip":
        with zipfile.ZipFile(path) as packed:
            if packed.getinfo(member).file_size > 1024 * 1024:
                raise ValueError("oversized build metadata")
            return json.loads(packed.read(member))
    with tarfile.open(path) as packed:
        if packed.getmember(member).size > 1024 * 1024:
            raise ValueError("oversized build metadata")
        return json.load(packed.extractfile(member))


def verify_release(output, version, commit):
    expected = expected_assets(version)
    found = sorted(p.name for p in output.iterdir() if p.name.endswith((".tar.gz", ".zip")))
    if found != expected:
        raise ValueError(f"release asset mismatch; missing={sorted(set(expected)-set(found))}, extra={sorted(set(found)-set(expected))}")
    records = []
    for name in expected:
        path = output / name
        checksum = f"{digest(path)}  {name}\n"
        if path.with_name(name + ".sha256").read_text() != checksum:
            raise ValueError(f"checksum mismatch: {name}")
        info = archive_metadata(path)
        component, target = asset_specs(version)[name]
        if any(info.get(k) != value for k, value in {
            "version": version, "tag": f"v{version}", "commit": commit, "component": component, "target": target,
        }.items()):
            raise ValueError(f"release metadata mismatch: {name}")
        records.append({"name": name, "sha256": digest(path), "size": path.stat().st_size})
    manifest = output / "release-manifest.json"
    manifest.write_text(json.dumps({"version": version, "tag": f"v{version}", "commit": commit, "targets": list(TARGETS), "assets": records}, indent=2) + "\n")
    sums = output / "SHA256SUMS"
    sums.write_text("".join(f"{r['sha256']}  {r['name']}\n" for r in records) + f"{digest(manifest)}  {manifest.name}\n")
    return [output / name for name in expected] + [manifest, sums]


def unpack(path, destination):
    if path.suffix == ".zip":
        with zipfile.ZipFile(path) as source:
            for name in source.namelist():
                if PurePosixPath(name).is_absolute() or ".." in PurePosixPath(name).parts or "\\" in name:
                    raise ValueError("unsafe ZIP member")
            source.extractall(destination)
    else:
        with tarfile.open(path) as source:
            source.extractall(destination, filter="data")
    children = list(destination.iterdir())
    if len(children) != 1 or not children[0].is_dir():
        raise ValueError("archive must have exactly one root directory")
    return children[0]



def smoke_source(root, output, version):
    with tempfile.TemporaryDirectory(prefix="restai-source-smoke-") as directory:
        source = unpack(output / asset_name("restai-sdk", version, "source"), Path(directory) / "sdk")
        # Never let another checkout's fresh fingerprints stand in for these bytes.
        env = dict(os.environ, CARGO_TARGET_DIR=str(Path(directory) / "target"))
        subprocess.run(["cargo", "check", "--locked", "--workspace", "--all-features"], cwd=source, env=env, check=True)
    print("PASS: extracted source SDK builds the complete workspace")


def smoke_native(output, version, target):
    """Run the shipped executable and load the shipped C library, not build-tree copies."""
    with tempfile.TemporaryDirectory(prefix="restai-release-smoke-") as directory:
        temp = Path(directory)
        cli = unpack(output / asset_name("restai", version, target), temp / "cli")
        binary = cli / ("restai.exe" if "windows" in target else "restai")
        text = subprocess.check_output([str(binary), "--version"], text=True)
        if text.strip() != f"restai {version}":
            raise ValueError(f"wrong binary version: {text!r}")
        subprocess.run([str(binary), "--config", str(cli / "restai.toml"), "--check"], check=True)
        ffi = unpack(output / asset_name("restai-client-embed", version, target), temp / "ffi")
        library = ctypes.CDLL(str(ffi / "lib" / native_libraries(target)[0]))
        if library.restai_client_abi_version() != 1:
            raise ValueError("unexpected C ABI version")
        class Buffer(ctypes.Structure):
            _fields_ = [("data", ctypes.POINTER(ctypes.c_uint8)), ("len", ctypes.c_size_t)]
        library.restai_client_new.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        library.restai_client_new.restype = Buffer
        library.restai_client_call.argtypes = [ctypes.c_uint64, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_size_t]
        library.restai_client_call.restype = Buffer
        library.restai_client_buffer_free.argtypes = [Buffer]
        library.restai_client_buffer_free.restype = None
        library.restai_client_close.argtypes = [ctypes.c_uint64]
        library.restai_client_close.restype = ctypes.c_uint32
        def value(buffer):
            try:
                return json.loads(ctypes.string_at(buffer.data, buffer.len))
            finally:
                library.restai_client_buffer_free(buffer)
        config = json.dumps({"upstream_url": "https://example.test/v1/messages", "upstream_protocol": "anthropic"}).encode()
        result = value(library.restai_client_new(config, len(config)))
        if not result["ok"]:
            raise ValueError(result)
        handle = result["value"]["handle"]
        try:
            request = json.dumps({"model": "example", "messages": [{"role": "user", "content": "hi"}], "max_tokens": 8}).encode()
            prepared = value(library.restai_client_call(handle, 1, request, len(request)))
            if not prepared["ok"] or prepared["value"]["url"] != "https://example.test/v1/messages":
                raise ValueError(prepared)
        finally:
            if library.restai_client_close(handle) != 1:
                raise ValueError("C ABI close failed")
        # Free the DLL before TemporaryDirectory cleanup on Windows.
        if os.name == "nt":
            import _ctypes
            _ctypes.FreeLibrary(library._handle)
        sdk = unpack(output / asset_name("restai-embed", version, target), temp / "rust-sdk")
        source = temp / "embed_probe.rs"
        source.write_text(
            'fn main() { let _ = restai_embed::GatewayConfig::default(); '
            'let registry = restai_embed::plugin::Registry::builtins(); '
            'assert!(registry.adapter("openai").is_ok()); }\n'
        )
        probe = temp / ("embed_probe.exe" if "windows" in target else "embed_probe")
        subprocess.run(embed_link_command(sdk, source, probe, target), check=True)
        subprocess.run([str(probe)], check=True)
    print(f"PASS: extracted CLI, Rust Embed linkage and native client ABI for {target}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    version = sub.add_parser("version")
    selection = version.add_mutually_exclusive_group(required=True)
    selection.add_argument("--run-number", type=int)
    selection.add_argument("--version", type=checked_version)
    version.add_argument("--github-output", type=Path)
    for command in ("stamp", "native", "wasm", "source", "verify", "smoke-native", "smoke-source"):
        p = sub.add_parser(command)
        p.add_argument("--version", required=True, type=checked_version)
        if command not in ("stamp",):
            p.add_argument("--output", type=Path, default=ROOT / "target/release-dist")
        if command in ("native", "smoke-native"):
            p.add_argument("--target", choices=TARGETS, required=True)
        if command == "native":
            p.add_argument("--build-messages", type=Path, default=ROOT / "target/release-build.jsonl")
        if command == "verify":
            p.add_argument("--commit", required=True)
    args = parser.parse_args()
    if args.command == "version":
        base = tomllib.loads((ROOT / "src/core/Cargo.toml").read_text())["package"]["version"]
        result = args.version or release_version(base, args.run_number)
        text = f"version={result}\ntag=v{result}\n"
        print(text, end="")
        if args.github_output:
            with args.github_output.open("a") as out:
                out.write(text)
    elif args.command == "stamp":
        stamp_version(ROOT, args.version)
    elif args.command == "native":
        package_native(ROOT, args.output, args.version, args.target, args.build_messages)
    elif args.command == "wasm":
        package_wasm(ROOT, args.output, args.version)
    elif args.command == "source":
        package_source(ROOT, args.output, args.version)
    elif args.command == "verify":
        verify_release(args.output, args.version, args.commit)
    elif args.command == "smoke-native":
        smoke_native(args.output, args.version, args.target)
    elif args.command == "smoke-source":
        smoke_source(ROOT, args.output, args.version)


if __name__ == "__main__":
    main()
