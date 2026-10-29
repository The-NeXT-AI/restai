"""Release contract tests: no GitHub access, no real publication, no platform toolchains."""
import io
import json
import re
from pathlib import Path
import tarfile
import tempfile
import tomllib
import unittest
from unittest.mock import patch
import zipfile

import release
import publish_release

VERSION = "0.1.42"
COMMIT = "a" * 40


class Temporary(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="restai-release-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.output = self.root / "dist"
        self.output.mkdir()

    def write(self, path, text="fixture"):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)
        return file

    def info(self, component, target, commit=COMMIT):
        return json.dumps({"version": VERSION, "tag": f"v{VERSION}", "commit": commit,
                           "target": target, "component": component}).encode()

    def assets(self):
        for name, (component, target) in release.asset_specs(VERSION).items():
            prefix = name.removesuffix(release.extension(target))
            release.archive(self.output / name, {f"{prefix}/build-info.json": self.info(component, target)})


class Versions(Temporary):
    def test_main_builds_have_unique_numeric_versions_and_reruns_are_idempotent(self):
        self.assertEqual(release.release_version("0.1.0", 42), VERSION)
        self.assertEqual(release.release_version("1.2.3", 42), "1.2.45")
        self.assertEqual(release.release_version("0.1.0", 42), release.release_version("0.1.0", 42))
        self.assertNotEqual(release.release_version("0.1.0", 43), VERSION)
        for number in (0, -1):
            with self.assertRaises(ValueError):
                release.release_version("0.1.0", number)
        for version in ("v0.1.0", "1.02.0", "0.1.0-dev", "0.1", "1.2.3\nmalicious"):
            with self.assertRaises(ValueError):
                release.checked_version(version)

    def workspace(self):
        self.write("Cargo.toml", '[workspace]\nmembers=["src/core","src/embed"]\n')
        for directory, name in (("core", "restai"), ("embed", "restai-embed")):
            self.write(f"src/{directory}/Cargo.toml", f'[package]\nname="{name}"\nversion = "0.1.0"\n[dependencies]\nexternal = "1"\n')
        self.write("Cargo.lock", 'version = 4\n\n[[package]]\nname = "restai"\nversion = "0.1.0"\n\n[[package]]\nname = "restai-embed"\nversion = "0.1.0"\n\n[[package]]\nname = "external"\nversion = "0.1.0"\n')
        self.write("src/client_embed/bindings/js/package.json", '{"name":"@restai/client-embed","version":"0.1.0"}')

    def test_stamp_keeps_manifest_lock_and_js_binding_versions_consistent(self):
        self.workspace()
        release.stamp_version(self.root, VERSION)
        for member in ("core", "embed"):
            self.assertEqual(tomllib.loads((self.root / f"src/{member}/Cargo.toml").read_text())["package"]["version"], VERSION)
        packages = tomllib.loads((self.root / "Cargo.lock").read_text())["package"]
        self.assertEqual([p["version"] for p in packages], [VERSION, VERSION, "0.1.0"])
        self.assertEqual(json.loads((self.root / "src/client_embed/bindings/js/package.json").read_text())["version"], VERSION)
        release.stamp_version(self.root, VERSION)  # rerun does not increment again

    def test_incomplete_lock_does_not_partially_stamp_workspace(self):
        self.workspace()
        lock = self.root / "Cargo.lock"
        lock.write_text(lock.read_text().replace('name = "restai-embed"', 'name = "missing"'))
        before = (self.root / "src/core/Cargo.toml").read_text()
        with self.assertRaises(ValueError):
            release.stamp_version(self.root, VERSION)
        self.assertEqual((self.root / "src/core/Cargo.toml").read_text(), before)


class Archives(Temporary):
    def test_reproducible_tar_zip_and_executable_permissions(self):
        executable = self.write("program", "#!/bin/sh\nexit 0\n")
        executable.chmod(0o755)
        for suffix in (".tar.gz", ".zip"):
            archive = self.output / ("sample" + suffix)
            release.archive(archive, {"sample/program": executable, "sample/info.txt": b"test"})
            original = archive.read_bytes()
            release.archive(archive, {"sample/info.txt": b"test", "sample/program": executable})
            self.assertEqual(original, archive.read_bytes())
            self.assertEqual(archive.with_name(archive.name + ".sha256").read_text(), f"{release.digest(archive)}  {archive.name}\n")
        with tarfile.open(self.output / "sample.tar.gz") as packed:
            self.assertEqual(packed.getmember("sample/program").mode, 0o755 if executable.stat().st_mode & 0o111 else 0o644)

    def test_unsafe_member_names_and_missing_inputs_fail_closed(self):
        for name in ("../escape", "/absolute", "sample/../../escape", "sample\\escape"):
            with self.assertRaises(ValueError):
                release.archive(self.output / "bad.zip", {name: b"data"})
        with self.assertRaises(ValueError):
            release.archive(self.output / "missing.tar.gz", {"file": self.root / "missing"})

    def native_fixture(self, target):
        for file in ("LICENSE", "README.md", "restai.toml", "src/embed/README.md", "src/client_embed/README.md", "src/client_embed/ffi/include/restai_client_embed.h", "src/client_embed/bindings/dotnet/RestaiClient.cs"):
            self.write(file)
        base = f"target/{target}/release"
        binary = self.write(f"{base}/restai.exe" if "windows" in target else f"{base}/restai")
        binary.chmod(0o755)
        for library in release.native_libraries(target):
            self.write(f"{base}/{library}")
        self.write(f"{base}/librestai_embed.rlib")
        self.write(f"{base}/deps/libdependency.rlib")
        self.write("target/release-build.jsonl", json.dumps({"reason": "build-finished", "success": True}) + "\n")

    def test_every_platform_has_cli_gateway_embed_and_real_c_abi_libraries(self):
        for target in release.TARGETS:
            self.native_fixture(target)
            with patch.object(release, "build_info", side_effect=lambda root, v, t, c: self.info(c, t)):
                paths = release.package_native(self.root, self.output, VERSION, target)
            self.assertEqual(len(paths), 3)
            for component, path in zip(release.COMPONENTS, paths):
                self.assertEqual(release.archive_metadata(path)["component"], component)
                self.assertTrue(path.with_name(path.name + ".sha256").is_file())
            ffi = paths[2]
            if "windows" in target:
                with zipfile.ZipFile(ffi) as packed:
                    self.assertTrue(any(n.endswith("/restai_client_embed_ffi.dll.lib") for n in packed.namelist()))

    def test_both_windows_archives_ship_native_import_libraries_not_host_libraries(self):
        for target in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"):
            self.native_fixture(target)
            native = self.write(f"registry/{target}/lib/windows.0.52.0.lib", target)
            self.write(f"registry/{target}/lib/not-a-library.txt", "ignored")
            host = self.write("target/host-only/native/windows.0.52.0.lib", "WRONG HOST ARCH")
            messages = self.write("target/release-build.jsonl", "\n".join(map(json.dumps, [
                {"reason": "build-script-executed",
                 "out_dir": str(self.root / f"target/{target}/release/build/windows-targets/out"),
                 "linked_paths": [f"native={native.parent}"]},
                {"reason": "build-script-executed",
                 "out_dir": str(self.root / "target/release/build/host-macro/out"),
                 "linked_paths": [f"native={host.parent}"]},
                {"reason": "build-finished", "success": True},
            ])) + "\n")
            with patch.object(release, "build_info", return_value=b"{}"):
                paths = release.package_native(self.root, self.output, VERSION, target, messages)
            with zipfile.ZipFile(paths[1]) as packed:
                prefix = paths[1].name.removesuffix(".zip")
                self.assertEqual(packed.read(f"{prefix}/lib/native/windows.0.52.0.lib"), target.encode())
                self.assertEqual([name for name in packed.namelist() if "/lib/native/" in name],
                                 [f"{prefix}/lib/native/windows.0.52.0.lib"])

    def test_native_link_collection_fails_on_incomplete_or_conflicting_builds(self):
        target = "aarch64-pc-windows-msvc"
        first = self.write("registry/one/windows.0.52.0.lib", "ARM64")
        second = self.write("registry/two/windows.0.52.0.lib", "X64")
        script = {"reason": "build-script-executed",
                  "out_dir": str(self.root / f"target/{target}/release/build/windows/out"),
                  "linked_paths": [f"native={first.parent}", f"native={second.parent}"]}
        for end in ([], [{"reason": "build-finished", "success": False}]):
            messages = self.write("messages.jsonl", "\n".join(map(json.dumps, end)))
            with self.assertRaisesRegex(ValueError, "successful Cargo build"):
                release.native_link_dependencies(self.root, target, messages)
        messages = self.write("messages.jsonl", "\n".join(map(json.dumps, [script, {"reason": "build-finished", "success": True}])))
        with self.assertRaisesRegex(ValueError, "conflicting native link library"):
            release.native_link_dependencies(self.root, target, messages)
        second.write_bytes(first.read_bytes())
        self.assertEqual(len(release.native_link_dependencies(self.root, target, messages)), 1)
        first.unlink()
        second.unlink()
        first.parent.rmdir()
        with self.assertRaisesRegex(ValueError, "missing Cargo native link directory"):
            release.native_link_dependencies(self.root, target, messages)

    def test_extracted_embed_probe_links_only_packaged_rust_and_native_dependencies(self):
        sdk = self.root / "extracted-sdk"
        for target in release.TARGETS:
            command = release.embed_link_command(sdk, self.root / "probe.rs", self.root / "probe", target)
            paths = [command[index + 1] for index, value in enumerate(command) if value == "-L"]
            self.assertEqual(paths, [f"dependency={sdk / 'lib/deps'}", f"native={sdk / 'lib/native'}"])
            self.assertNotIn(str(self.root / "target"), " ".join(command))
            self.assertIn("lto=thin", command)

    def test_missing_static_library_never_silently_produces_partial_sdk(self):
        target = release.TARGETS[0]
        self.native_fixture(target)
        (self.root / f"target/{target}/release/librestai_client_embed_ffi.a").unlink()
        with patch.object(release, "build_info", return_value=b"{}"), self.assertRaises(ValueError):
            release.package_native(self.root, self.output, VERSION, target)

    def test_wasm_archive_requires_both_host_loaders_and_baseline_simd(self):
        self.write("LICENSE")
        self.write("src/client_embed/README.md")
        self.write("src/client_embed/bindings/js/index.mjs")
        for flavor in ("", "/simd"):
            for host in ("node", "web"):
                for name in ("restai_client_embed.js", "restai_client_embed_bg.wasm", "restai_client_embed.d.ts"):
                    self.write(f"target/client_embed/release{flavor}/{host}/{name}")
        with patch.object(release, "build_info", return_value=b"{}"):
            archive = release.package_wasm(self.root, self.output, VERSION)
            with tarfile.open(archive) as packed:
                self.assertTrue(any("/baseline/node/" in n for n in packed.getnames()))
                self.assertTrue(any("/simd/web/" in n for n in packed.getnames()))
            (self.root / "target/client_embed/release/simd/web/restai_client_embed_bg.wasm").unlink()
            with self.assertRaises(ValueError):
                release.package_wasm(self.root, self.output, VERSION)

    def source_files(self):
        return ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".gitattributes",
                "src/embed/Cargo.toml", "src/gateway_runtime/Cargo.toml", "src/kernel/Cargo.toml",
                "vendor/README.md", "vendor/rquickjs-provenance.json",
                "vendor/rquickjs-core/Cargo.toml", "vendor/rquickjs-core/LICENSE",
                "vendor/rquickjs-sys/Cargo.toml", "vendor/rquickjs-sys/LICENSE",
                "vendor/rquickjs-sys/build.rs", "vendor/rquickjs-sys/quickjs/quickjs.c",
                "vendor/rquickjs-sys/quickjs/LICENSE"]

    def test_source_sdk_keeps_workspace_paths_but_excludes_backups_benchmarks_and_untracked_files(self):
        tracked = self.source_files() + ["src/gateway_runtime/src/config.rs.orig", "docs/benchmarks/large.tar.gz"]
        for path in tracked:
            self.write(path)
        self.write(".env", "SECRET")
        with patch.object(release.subprocess, "check_output", return_value="\0".join(tracked).encode()) as query, patch.object(release, "build_info", return_value=b"{}"):
            archive = release.package_source(self.root, self.output, VERSION)
        self.assertIn("vendor", query.call_args.args[0])
        with tarfile.open(archive) as packed:
            names = packed.getnames()
            for path in self.source_files():
                self.assertTrue(any(n.endswith("/" + path) for n in names), path)
            self.assertTrue(any(n.endswith("/src/embed/Cargo.toml") for n in names))
            self.assertTrue(any(n.endswith("/rust-toolchain.toml") for n in names))
            self.assertTrue(any(n.endswith("/.gitattributes") for n in names))
            self.assertFalse(any(n.endswith(".orig") or "/benchmarks/" in n or ".env" in n for n in names))


    def test_source_sdk_refuses_untracked_vendored_dependency_or_missing_license(self):
        tracked = self.source_files()
        for path in tracked:
            self.write(path)
        for missing in ("vendor/rquickjs-core/Cargo.toml", "vendor/rquickjs-core/LICENSE",
                        "vendor/rquickjs-sys/Cargo.toml", "vendor/rquickjs-sys/quickjs/LICENSE"):
            with self.subTest(missing=missing):
                listed = [name for name in tracked if name != missing]
                with patch.object(release.subprocess, "check_output", return_value="\0".join(listed).encode()):
                    with self.assertRaisesRegex(ValueError, "source SDK missing"):
                        release.package_source(self.root, self.output, VERSION)


    def test_source_sdk_smoke_uses_a_fresh_target_directory(self):
        manifest = self.write("Cargo.toml", '[package]\nname="probe"\nversion="0.1.0"\n')
        release.archive(self.output / release.asset_name("restai-sdk", VERSION, "source"),
                        {"sdk/Cargo.toml": manifest})
        with patch.object(release.subprocess, "run") as run:
            release.smoke_source(self.root, self.output, VERSION)
        args = run.call_args
        target = Path(args.kwargs["env"]["CARGO_TARGET_DIR"])
        self.assertNotEqual(target, self.root / "target")
        self.assertEqual(target.name, "target")
        self.assertEqual(target.parent, Path(args.kwargs["cwd"]).parents[1])
        self.assertEqual(args.args[0], ["cargo", "check", "--locked", "--workspace", "--all-features"])
        self.assertTrue(args.kwargs["check"])


class Verification(Temporary):
    def test_exact_six_platform_inventory_checksums_and_provenance_are_required(self):
        self.assets()
        files = release.verify_release(self.output, VERSION, COMMIT)
        self.assertEqual(len(files), 22)
        manifest = json.loads((self.output / "release-manifest.json").read_text())
        self.assertEqual(len(manifest["assets"]), 20)
        self.assertEqual(len((self.output / "SHA256SUMS").read_text().splitlines()), 21)
        missing = self.output / release.expected_assets(VERSION)[0]
        missing.unlink()
        with self.assertRaisesRegex(ValueError, "missing="):
            release.verify_release(self.output, VERSION, COMMIT)

    def test_corrupt_asset_or_wrong_commit_cannot_be_published(self):
        self.assets()
        path = self.output / release.expected_assets(VERSION)[0]
        path.write_bytes(path.read_bytes() + b"corruption")
        with self.assertRaisesRegex(ValueError, "checksum"):
            release.verify_release(self.output, VERSION, COMMIT)
        path.with_name(path.name + ".sha256").write_text(f"{release.digest(path)}  {path.name}\n")
        with self.assertRaisesRegex(ValueError, "metadata"):
            release.verify_release(self.output, VERSION, "b" * 40)


class FakeGitHub:
    def __init__(self, commit=COMMIT, fail_upload=False):
        self.commit, self.fail_upload = commit, fail_upload
        self.calls, self.assets = [], []
        self.release = None

    def request(self, method, path, body=None, missing=False):
        self.calls.append((method, path, body))
        if path.startswith("/git/ref/tags/"):
            return {"object": {"type": "commit", "sha": self.commit}}
        if path.startswith("/releases/tags/"):
            return self.release
        if method == "POST" and path == "/releases":
            self.release = {"id": 1, "draft": True, "assets": self.assets, "upload_url": "https://uploads.github.com/test", "html_url": "https://github.com/example/restai/releases/tag/v0.1.42"}
            return self.release
        if method == "DELETE":
            asset_id = int(path.rsplit("/", 1)[1])
            self.assets[:] = [a for a in self.assets if a["id"] != asset_id]
            return None
        if method == "PATCH":
            self.release.update(body)
        return self.release

    def upload(self, url, path):
        if self.fail_upload:
            raise RuntimeError("simulated upload outage")
        asset = {"id": len(self.assets) + 1, "name": path.name, "state": "uploaded", "size": path.stat().st_size}
        self.assets.append(asset)
        return asset


class Publication(Temporary):
    def test_publish_only_after_complete_upload_and_never_overwrite_published_release(self):
        self.assets()
        api = FakeGitHub()
        result = publish_release.publish(api, self.output, VERSION, COMMIT)
        self.assertFalse(result["draft"])
        self.assertEqual(len(api.assets), 22)
        self.assertEqual(api.calls[-1][0], "PATCH")
        self.assertEqual(api.calls[-1][2]["make_latest"], "legacy")
        mutations = sum(method != "GET" for method, *_ in api.calls)
        publish_release.publish(api, self.output, VERSION, COMMIT)
        self.assertEqual(sum(method != "GET" for method, *_ in api.calls), mutations)

    def test_failed_upload_stays_draft_and_retry_can_complete(self):
        self.assets()
        api = FakeGitHub(fail_upload=True)
        with self.assertRaises(RuntimeError):
            publish_release.publish(api, self.output, VERSION, COMMIT)
        self.assertTrue(api.release["draft"])
        self.assertFalse(any(method == "PATCH" for method, *_ in api.calls))
        api.fail_upload = False
        self.assertFalse(publish_release.publish(api, self.output, VERSION, COMMIT)["draft"])

    def test_partial_draft_assets_are_replaced_before_retry_publish(self):
        self.assets()
        api = FakeGitHub()
        api.release = {"id": 1, "draft": True, "assets": api.assets, "upload_url": "https://uploads.github.com/test"}
        names = release.expected_assets(VERSION)
        api.assets.extend([{"id": 10, "name": names[0]}, {"id": 11, "name": names[1]}])
        result = publish_release.publish(api, self.output, VERSION, COMMIT)
        self.assertFalse(result["draft"])
        self.assertEqual(len(api.assets), 22)
        self.assertTrue(any(method == "DELETE" for method, *_ in api.calls))

    def test_unrelated_draft_assets_are_not_deleted(self):
        self.assets()
        api = FakeGitHub()
        api.release = {"id": 1, "draft": True, "assets": [{"id": 9, "name": "human-notes.txt"}]}
        with self.assertRaisesRegex(ValueError, "unrelated"):
            publish_release.publish(api, self.output, VERSION, COMMIT)
        self.assertFalse(any(method == "DELETE" for method, *_ in api.calls))

    def test_existing_tag_at_another_commit_is_never_moved(self):
        self.assets()
        api = FakeGitHub(commit="b" * 40)
        with self.assertRaisesRegex(ValueError, "another commit"):
            publish_release.publish(api, self.output, VERSION, COMMIT)
        self.assertFalse(any(method != "GET" for method, *_ in api.calls))

    def test_token_uploads_must_not_redirect_or_use_untrusted_hosts(self):
        api = publish_release.GitHub("example/restai", "fake-token")
        file = self.write("file", "artifact")
        for url in ("http://uploads.github.com/file", "https://evil.example/file"):
            with self.assertRaises(ValueError):
                api.upload(url, file)
        with self.assertRaises(ValueError):
            publish_release.NoRedirect().redirect_request(None, None, 302, "", {}, "https://evil.example")


class WorkflowContract(unittest.TestCase):
    def test_local_tokenizers_are_opt_in_without_removing_the_feature(self):
        cli = tomllib.loads((release.ROOT / "src/core/Cargo.toml").read_text())
        self.assertEqual(cli["features"]["default"], ["protocols", "javascript"])
        self.assertEqual(cli["features"]["local-tokenizers"],
                         ["restai-gateway-runtime/local-tokenizers"])
        runtime = tomllib.loads((release.ROOT / "src/gateway_runtime/Cargo.toml").read_text())
        for dependency in ("tokenizers", "minijinja", "minijinja-contrib"):
            self.assertTrue(runtime["dependencies"][dependency]["optional"])
            self.assertIn(f"dep:{dependency}", runtime["features"]["local-tokenizers"])

    def test_cli_release_does_not_unify_full_sdk_features(self):
        workflow = (release.ROOT / ".github/workflows/release.yml").read_text()
        native = workflow.split("  native:\n", 1)[1].split("  wasm-and-source:\n", 1)[0]
        builds = re.findall(r"^\s*(cargo build [^\n]+)$", native, re.MULTILINE)
        self.assertEqual(len(builds), 2)
        sdk, cli = builds
        self.assertIn("-p restai-embed -p restai-client-embed-ffi --all-features", sdk)
        self.assertNotRegex(sdk, r"-p restai(?:\s|$)")
        self.assertIn("-p restai --bin restai", cli)
        for option in ("--all-features", "--features", "--no-default-features", "--workspace"):
            self.assertNotIn(option, cli)
        self.assertIn('tee -a "$RUNNER_TEMP/release-build.jsonl"', native)
        self.assertIn("cargo test --locked -p restai --test tokenizer_features",
                      self.ci_job("check"))

    def test_release_matrix_matches_packaging_inventory(self):
        import re
        workflow = (release.ROOT / ".github/workflows/release.yml").read_text()
        targets = re.findall(r"^\s+target: ([a-z0-9_-]+)$", workflow, re.MULTILINE)
        self.assertEqual(sorted(targets), sorted(release.TARGETS))
        self.assertIn("workflow_call:", workflow)
        self.assertIn("smoke-native", workflow)
        self.assertNotIn("workflow_run:", workflow)
        self.assertNotIn("pull_request_target:", workflow)
        self.assertIn("--message-format=json-render-diagnostics", workflow)
        self.assertIn('--build-messages "$RUNNER_TEMP/release-build.jsonl"', workflow)
        wasm = workflow.split("  wasm-and-source:\n", 1)[1].split("  publish:\n", 1)[0]
        self.assertLess(wasm.index("cargo fetch --locked"), wasm.index("bash src/client_embed/scripts/build.sh"))

    def test_ci_compacts_debug_artifacts_without_weakening_release_or_checks(self):
        workflow = (release.ROOT / ".github/workflows/ci.yml").read_text()
        for setting in ("CARGO_PROFILE_DEV_DEBUG: '0'", "CARGO_PROFILE_TEST_DEBUG: '0'",
                        "CARGO_INCREMENTAL: '0'", "CARGO_BUILD_JOBS: '4'"):
            self.assertIn(setting, workflow)
        self.assertIn("ci-compact-debug-v1", workflow)
        self.assertIn("Report Linux runner resources after checks", workflow)
        for required in ("cargo test --locked --workspace --all-features --all-targets",
                         "cargo test --locked --no-default-features --all-targets",
                         "-D warnings", "python scripts/smoke.py"):
            self.assertIn(required, workflow)
        for forbidden in ("continue-on-error", "DEBUG_ASSERTIONS", "OVERFLOW_CHECKS",
                          "CARGO_PROFILE_RELEASE", "--exclude"):
            self.assertNotIn(forbidden, workflow)
        publishing = (release.ROOT / ".github/workflows/release.yml").read_text()
        self.assertNotIn("CARGO_PROFILE_", publishing)
        self.assertNotIn("CARGO_INCREMENTAL", publishing)

    def ci_job(self, job):
        workflow = (release.ROOT / ".github/workflows/ci.yml").read_text()
        match = re.search(r"^  " + re.escape(job) + r":\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)", workflow, re.MULTILINE | re.DOTALL)
        self.assertIsNotNone(match, job)
        return match.group(1)

    def test_release_contracts_run_in_parallel_with_debug_on_all_three_systems(self):
        debug, contracts = self.ci_job("check"), self.ci_job("release-contracts")
        for block in (debug, contracts):
            self.assertIn("os: [ubuntu-latest, macos-latest, windows-latest]", block)
            self.assertNotIn("    needs:", block)
            self.assertIn("fail-fast: false", block)
            self.assertIn("toolchain: '1.95.0'", block)
        commands = (
            "cargo test --locked --release -p restai-kernel --test json --test metering --test protocols --test multimodal --test operations --test conformance --test operation_conformance --test interactions --test session",
            "cargo test --locked --release -p restai --test modules",
        )
        for command in commands:
            self.assertEqual(contracts.count(command), 1)
            self.assertNotIn(command, debug)
        self.assertNotIn("--no-default-features", contracts)
        self.assertIn("ci-release-contracts-v1", contracts)
        profile = tomllib.loads((release.ROOT / "Cargo.toml").read_text())["profile"]["release"]
        self.assertEqual(profile["lto"], "thin")
        self.assertEqual(profile["codegen-units"], 1)

    def test_feature_matrices_keep_all_combinations_with_one_writer_per_cache_family(self):
        expected = ["protocol-openai", "protocol-anthropic", "protocol-gemini", "protocol-typesafe",
                    "protocol-openai,protocol-anthropic", "protocol-openai,protocol-gemini",
                    "protocol-anthropic,protocol-gemini", "protocols"]
        protocols = self.ci_job("protocol-modules")
        features = re.findall(r"^          - (.*)$", protocols, re.MULTILINE)
        self.assertEqual(features, expected + ["javascript", "javascript,protocol-openai",
                                              "javascript,protocol-anthropic", "javascript,protocol-gemini"])
        self.assertIn("key: ${{ startsWith(matrix.features, 'javascript') && 'javascript' || 'native' }}", protocols)
        self.assertIn("save-if: ${{ github.ref == 'refs/heads/main' && (matrix.features == 'protocols' || matrix.features == 'javascript,protocol-openai') }}", protocols)
        self.assertIn('--no-default-features --features "${{ matrix.features }}" --all-targets', protocols)
        kernel = self.ci_job("kernel-protocol-contracts")
        self.assertEqual(re.findall(r"^          - (.*)$", kernel, re.MULTILINE), ['""'] + expected)
        self.assertIn("save-if: ${{ github.ref == 'refs/heads/main' && matrix.features == 'protocols' }}", kernel)
        self.assertIn("--test conformance --test operation_conformance", kernel)

    def test_wasm_tool_cache_is_isolated_version_checked_and_shared_by_ci_and_release(self):
        client = self.ci_job("client-wasm")
        publishing = (release.ROOT / ".github/workflows/release.yml").read_text()
        wasm = publishing.split("  wasm-and-source:\n", 1)[1].split("  publish:\n", 1)[0]
        for block in (client, wasm):
            self.assertIn("uses: ./.github/actions/setup-wasm-bindgen", block)
            self.assertIn("cache-bin: false", block)
            self.assertNotIn("cargo install wasm-bindgen-cli", block)
            self.assertLess(block.index("uses: ./.github/actions/setup-wasm-bindgen"), block.index("bash src/client_embed/scripts/build.sh"))
        action = (release.ROOT / ".github/actions/setup-wasm-bindgen/action.yml").read_text()
        self.assertIn("using: composite", action)
        self.assertIn("${{ runner.temp }}/restai-wasm-bindgen-cli-0.2.129", action)
        self.assertIn("${{ runner.os }}-${{ runner.arch }}-${{ steps.platform.outputs.image }}-0.2.129", action)
        self.assertIn("--version 0.2.129", action)
        self.assertIn("github.ref == 'refs/heads/main'", action)
        self.assertNotIn("restore-keys:", action)
        self.assertNotIn(".cargo", action)
        self.assertNotIn("hashFiles", action)
        for external in re.findall(r"uses: (actions/[^\s]+)", action):
            self.assertRegex(external, r"@[0-9a-f]{40}$")
        packages = tomllib.loads((release.ROOT / "Cargo.lock").read_text())["package"]
        self.assertEqual({p["version"] for p in packages if p["name"] == "wasm-bindgen"}, {"0.2.129"})

    def test_publish_is_gated_by_all_ci_jobs_and_only_main(self):
        workflow = (release.ROOT / ".github/workflows/ci.yml").read_text()
        block = workflow.split("  release:\n", 1)[1]
        needs = re.search(r"^    needs: \[([^\]]+)\]$", block, re.MULTILINE)
        self.assertIsNotNone(needs)
        self.assertEqual({job.strip() for job in needs.group(1).split(",")},
                         {"check", "release-contracts", "protocol-modules", "client-wasm",
                          "kernel-protocol-contracts", "workflow-check"})
        self.assertIn("github.ref == 'refs/heads/main'", block)
        self.assertIn("uses: ./.github/workflows/release.yml", block)
        self.assertNotIn("cancel-in-progress: true", workflow)


if __name__ == "__main__":
    unittest.main()
