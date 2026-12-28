import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import source_update as source


class SourceUpdateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        source.git(self.repo, "init")
        source.git(self.repo, "config", "user.name", "Source update test")
        source.git(self.repo, "config", "user.email", "source-update@example.invalid")
        (self.repo / "policy").write_text("upstream\n")
        self.commit("base")
        source.git(self.repo, "tag", "rust-v1.0.0")
        self.base = source.git(self.repo, "rev-parse", "HEAD").stdout.strip()
        self.config = {"cache": str(self.root / "cache"), "state": str(self.root / "state"),
                       "codex": {"repository": str(self.repo), "target_dir": str(self.root / "target"),
                                 "patches": []}}
        self.updater = source.Updater(self.config)

    def commit(self, title):
        source.git(self.repo, "add", "-A")
        source.git(self.repo, "commit", "-m", title)

    def make_patch(self, name, filename, contents):
        source.git(self.repo, "checkout", "-b", name, self.base)
        (self.repo / filename).write_text(contents)
        self.commit(name)
        return {"ref": name, "base": "rust-v1.0.0"}

    def test_version_probe_hides_label_without_using_a_new_cli_flag(self):
        binary = self.root / "codex"
        binary.write_text("#!/usr/bin/env python3\nimport os, sys\n"
                          "assert sys.argv[1:] == ['--version']\n"
                          "print('codex-cli 0.180.0' + ('' if os.environ.get('CODEX_HIDE_PATCH_INFO') == '1' else ' (13steinj patched)'))\n")
        binary.chmod(0o755)
        with patch.dict(os.environ, {"CODEX_HIDE_PATCH_INFO": "0"}):
            self.assertEqual(source.codex_version(binary), "codex-cli 0.180.0")
            self.assertEqual(os.environ["CODEX_HIDE_PATCH_INFO"], "0")

    def test_multiple_patch_branches_merge_without_importing_unreleased_upstream(self):
        patches = [self.make_patch("patch-one", "one", "local one\n"),
                   self.make_patch("patch-two", "two", "local two\n")]
        source.git(self.repo, "checkout", "-b", "next-release", self.base)
        (self.repo / "released").write_text("released\n")
        self.commit("release")
        upstream = source.git(self.repo, "rev-parse", "HEAD").stdout.strip()
        (self.repo / "unreleased").write_text("unreleased\n")
        self.commit("unreleased")
        spec = {"patches": patches}
        with patch.object(source, "commit_message", side_effect=lambda value: value):
            checkout, ref, conflict = self.updater.merge("cli", self.repo, spec, upstream, spec, {})
        self.assertFalse(conflict)
        self.assertTrue((checkout / "one").is_file())
        self.assertTrue((checkout / "two").is_file())
        self.assertTrue((checkout / "released").is_file())
        self.assertFalse((checkout / "unreleased").exists())
        for entry in patches:
            self.assertEqual(source.git(checkout, "merge-base", "--is-ancestor", entry["ref"], "HEAD").returncode, 0)

    def test_textual_conflict_remains_in_index_for_codex(self):
        entry = self.make_patch("local-policy", "policy", "patched\n")
        source.git(self.repo, "checkout", "-b", "changed-upstream", self.base)
        (self.repo / "policy").write_text("new upstream\n")
        self.commit("change")
        upstream = source.git(self.repo, "rev-parse", "HEAD").stdout.strip()
        with patch.object(source, "commit_message", side_effect=lambda value: value):
            checkout, _, conflict = self.updater.merge("cli", self.repo, {"patches": [entry]}, upstream, {}, {})
        self.assertTrue(conflict)
        self.assertTrue(source.git(checkout, "ls-files", "-u").stdout)

    def test_aliases_of_a_cumulative_patch_are_merged_once_without_dropping_it(self):
        entry = self.make_patch("cumulative", "required-feature", "preserve me\n")
        source.git(self.repo, "branch", "cumulative-alias", "cumulative")
        spec = {"patches": [entry, {"ref": "cumulative-alias", "base": "rust-v1.0.0"}]}
        previous = {"upstream": self.base, "resolved_ref": "cumulative"}
        with patch.object(source, "commit_message", side_effect=lambda value: value):
            checkout, _, conflict = self.updater.merge("desktop-wrapper", self.repo, spec, self.base, {}, previous)
        self.assertFalse(conflict)
        self.assertEqual((checkout / "required-feature").read_text(), "preserve me\n")

    def test_carries_semantic_repairs_from_previous_validated_ref(self):
        source.git(self.repo, "checkout", "-b", "validated", self.base)
        (self.repo / "semantic-fix").write_text("retained\n")
        self.commit("repair")
        source.git(self.repo, "checkout", "-b", "next", self.base)
        (self.repo / "released").write_text("new release\n")
        self.commit("release")
        upstream = source.git(self.repo, "rev-parse", "HEAD").stdout.strip()
        previous = {"upstream": self.base, "resolved_ref": "validated"}
        with patch.object(source, "commit_message", side_effect=lambda value: value):
            checkout, _, conflict = self.updater.merge("desktop-core", self.repo, {"patches": []}, upstream, {}, previous)
        self.assertFalse(conflict)
        self.assertEqual((checkout / "semantic-fix").read_text(), "retained\n")

    def test_rejects_patch_based_on_future_release(self):
        source.git(self.repo, "checkout", "-b", "future", self.base)
        (self.repo / "future").write_text("future\n")
        self.commit("future")
        future = source.git(self.repo, "rev-parse", "HEAD").stdout.strip()
        spec = {"patches": [{"ref": "future", "base": future}]}
        with self.assertRaisesRegex(source.UpdateError, "newer/unrelated"):
            self.updater.merge("cli", self.repo, spec, self.base, {}, {})

    def test_parallel_release_version_commits_are_mergeable_and_retain_conflicts(self):
        source.git(self.repo, "checkout", "-b", "old-release", self.base)
        (self.repo / "codex-rs").mkdir()
        (self.repo / "codex-rs/Cargo.toml").write_text('version = "1.0.1"\n')
        self.commit("release version")
        source.git(self.repo, "tag", "rust-v1.0.1")
        source.git(self.repo, "checkout", "-b", "release-patch")
        (self.repo / "patch").write_text("local patch\n")
        self.commit("patch")
        source.git(self.repo, "checkout", "-b", "new-release", self.base)
        (self.repo / "codex-rs").mkdir()
        (self.repo / "codex-rs/Cargo.toml").write_text('version = "1.0.2"\n')
        self.commit("next version")
        source.git(self.repo, "tag", "rust-v1.0.2")
        upstream = source.git(self.repo, "rev-parse", "HEAD").stdout.strip()
        spec = {"patches": [{"ref": "release-patch", "base": "rust-v1.0.1"}]}
        with patch.object(source, "commit_message", side_effect=lambda value: value):
            checkout, _, conflict = self.updater.merge("cli", self.repo, spec, upstream, {}, {})
        self.assertTrue(conflict)
        self.assertTrue((checkout / "patch").exists())

    def test_older_desktop_tag_ports_only_local_delta_without_newer_upstream(self):
        source.git(self.repo, "checkout", "-b", "future-stable", self.base)
        (self.repo / "future-upstream").write_text("must not leak into desktop\n")
        self.commit("future upstream")
        source.git(self.repo, "tag", "rust-v2.0.0")
        source.git(self.repo, "checkout", "-b", "future-local-patch")
        (self.repo / "local-feature").write_text("required local behavior\n")
        self.commit("local feature")
        spec = {"patches": [{"ref": "future-local-patch", "base": "rust-v2.0.0"}]}
        with patch.object(source, "commit_message", side_effect=lambda value: value):
            checkout, _, conflict = self.updater.merge("desktop-core", self.repo, spec, self.base, {}, {})
        self.assertFalse(conflict)
        self.assertEqual((checkout / "local-feature").read_text(), "required local behavior\n")
        self.assertFalse((checkout / "future-upstream").exists())
        self.assertEqual(source.git(checkout, "merge-base", "--is-ancestor", "future-local-patch", "HEAD").returncode, 0)

    def test_atomic_cli_promotion_preserves_previous_and_desktop_install(self):
        install = self.root / "cli-install"
        desktop = self.root / "desktop-install"
        desktop.mkdir()
        (desktop / "current").write_text("desktop remains independent")
        first, second = self.root / "first", self.root / "second"
        first.mkdir(); second.mkdir()
        self.config.update({"command": "/trusted/codex-source-update",
                            "cli": {"install_root": str(install), "launcher": str(self.root / "bin/codex")}})
        self.updater.install_cli({"bundle": str(first)})
        self.updater.install_cli({"bundle": str(second)})
        self.assertEqual((install / "current").resolve(), second)
        self.assertEqual((install / "previous").resolve(), first)
        self.assertEqual((desktop / "current").read_text(), "desktop remains independent")

    def test_launcher_preparation_failure_preserves_cli_selection(self):
        install = self.root / "cli-install"
        first, second = self.root / "first", self.root / "second"
        first.mkdir(); second.mkdir()
        self.config.update({"command": "/trusted/codex-source-update",
                            "cli": {"install_root": str(install), "launcher": str(self.root / "bin/codex")}})
        self.updater.install_cli({"bundle": str(first)})
        with patch.object(self.updater, "write_cli_launcher", side_effect=OSError("disk full")):
            with self.assertRaisesRegex(OSError, "disk full"):
                self.updater.install_cli({"bundle": str(second)})
        self.assertEqual((install / "current").resolve(), first)
        self.assertFalse((install / "previous").exists())
        self.assertFalse((install / "transaction.json").exists())

    def test_cli_launcher_exports_source_root_without_modifying_daemon_or_codex_home(self):
        install = self.root / "cli-install"
        launcher = self.root / "bin/codex"
        self.config.update({"command": "/trusted/codex-source-update",
                            "cli": {"install_root": str(install), "launcher": str(launcher)}})
        self.updater.write_cli_launcher(launcher, install)
        body = launcher.read_text()
        self.assertIn(f"os.environ['CODEX_SOURCE_CLI_ROOT'] = {str(install)!r}", body)
        self.assertIn("os.environ['CODEX_SOURCE_UPDATE_KIND'] = 'cli'", body)
        self.assertNotIn("CODEX_HOME", body)
        self.assertNotIn("packages/standalone", body)
        self.assertNotIn("daemon.pid", body)

    def test_pinned_resolver_survives_rebuild_with_its_runtime(self):
        bundle = self.root / "release"
        (bundle / "bin").mkdir(parents=True)
        binary = bundle / "bin/codex"
        binary.write_text("validated patched resolver")
        (bundle / "codex-package.json").write_text("{}")
        (bundle / "runtime").mkdir()
        (bundle / "runtime/library").write_text("matched runtime")
        pinned = self.updater.pin_resolver(binary, self.root / "logs")
        binary.write_text("rebuilt candidate")
        self.assertEqual(pinned.read_text(), "validated patched resolver")
        self.assertEqual((pinned.parent.parent / "runtime/library").read_text(), "matched runtime")

    def test_bootstrap_pin_does_not_copy_unrelated_cargo_artifacts(self):
        binary = self.root / "target/release/codex"
        binary.parent.mkdir(parents=True)
        binary.write_text("bootstrap")
        (binary.parent / "unrelated").write_text("do not copy")
        pinned = self.updater.pin_resolver(binary, self.root / "logs")
        self.assertEqual(pinned.read_text(), "bootstrap")
        self.assertFalse((pinned.parent / "unrelated").exists())

    def test_desktop_repair_invalidates_compiled_builder_cache(self):
        spec = {"upstream_ref": "HEAD", "patches": []}
        identity = {"upstream": self.base, "patches": [],
                    "feature_hash": hashlib.sha256(b"{}").hexdigest(), "all_optional_features": False}
        self.config["desktop"] = spec
        source.atomic_json(self.updater.state / "desktop-wrapper.json", {
            "identity": identity, "checkout": str(self.repo), "upstream": self.base,
            "resolved_ref": "HEAD", "built_commit": "before-repair", "repair_commit": "after-repair"})
        source.atomic_json(self.updater.state / "desktop-core.json", {"bundle": str(self.root / "core")})
        helper = self.updater.cache / "desktop-target/release/codex-update-manager"
        helper.parent.mkdir(parents=True)
        helper.write_text("stale updater")
        original_run = source.run
        def build(args, **kwargs):
            if str(args[0]) == "git":
                return original_run(args, **kwargs)
            if "build" in args:
                helper.write_text("repaired updater")
            return subprocess.CompletedProcess(args, 0, stdout="", stderr="")
        destination = self.root / "prepared"
        with patch.object(self.updater, "source", return_value=(self.repo, spec)), \
             patch.object(self.updater, "merge", return_value=(self.repo, "HEAD", False)) as merge, \
             patch.object(self.updater, "review"), patch.object(source, "run", side_effect=build):
            self.updater.desktop_builder(destination)
        merge.assert_called_once()
        self.assertEqual((destination / "target/release/codex-update-manager").read_text(), "repaired updater")

    def test_desktop_trigger_overrides_cli_routing_without_installing_cli(self):
        config = {**self.config, "command": "/trusted/codex-source-update", "desktop": {}}
        with patch.object(source, "load_config", return_value=(config, self.root / "config.json")), \
             patch.dict(os.environ, {"CODEX_SOURCE_UPDATE_KIND": "cli"}), \
             patch.object(source, "run") as run_command, patch.object(source.Updater, "install_cli") as cli:
            source.main(["desktop"])
        cli.assert_not_called()
        self.assertEqual(run_command.call_args.args[0], ["codex-update-manager", "check-now"])
        env = run_command.call_args.kwargs["env"]
        self.assertEqual(env["CODEX_SOURCE_UPDATE_COMMAND"], config["command"])
        self.assertEqual(env["CODEX_SOURCE_UPDATE_KIND"], "desktop")

    def test_source_builder_stages_only_enabled_resources_without_cargo_workspaces(self):
        checkout = Path(__file__).resolve().parents[2]
        destination = self.root / "minimal-builder"
        features = self.root / "features.json"
        features.write_text(json.dumps({"enabled": ["pet-overlay", "mcp-helper-reaper"]}))
        env = {**os.environ, "REPO_DIR": str(checkout), "PACKAGE_NAME": "codex-desktop",
               "CODEX_LINUX_FEATURES_CONFIG": str(features)}
        source.run(["bash", "-euc", 'source "$REPO_DIR/scripts/lib/package-common.sh"; '
                    'stage_update_builder_source_files "$1"', "test", destination], env=env)
        self.assertTrue((destination / "install.sh").is_file())
        self.assertTrue((destination / "scripts/source-updates/source_update.py").is_file())
        self.assertFalse((destination / "scripts/source-updates/test_source_update.py").exists())
        self.assertFalse((destination / "scripts/source-updates/__pycache__").exists())
        self.assertFalse((destination / "linux-features/computer-use-linux").exists())
        self.assertFalse((destination / "plugins/openai-bundled/plugins/unified-computer-use").exists())
        for relative in ["pet-overlay/kwin-helper", "mcp-helper-reaper/reaper"]:
            self.assertFalse((destination / "linux-features" / relative / "Cargo.toml").exists())
            self.assertFalse((destination / "linux-features" / relative / "src").exists())
        self.assertEqual(json.loads((destination / "linux-features/features.json").read_text())["enabled"],
                         ["pet-overlay", "mcp-helper-reaper"])

    def test_source_helpers_preserve_standalone_and_shared_cargo_stage_paths(self):
        destination = self.root / "builder"
        shared = self.updater.cache / "desktop-target/release"
        shared.mkdir(parents=True)
        names = ["codex-pet-kwin", "codex-mcp-helper-reaper", "codex-read-aloud-linux"]
        for name in names:
            relative = {names[0]: "linux-features/pet-overlay/kwin-helper/target/release",
                        names[1]: "linux-features/mcp-helper-reaper/reaper/target/release"}.get(name)
            binary = (self.repo / relative if relative else shared) / name
            binary.parent.mkdir(parents=True, exist_ok=True)
            binary.write_text("built " + name)
            binary.chmod(0o755)
        self.updater.stage_desktop_helpers(self.repo, destination, ["pet-overlay", "mcp-helper-reaper"])
        for relative, name in [("pet-overlay/kwin-helper", names[0]), ("mcp-helper-reaper/reaper", names[1])]:
            binary = destination / "linux-features" / relative / "target/release" / name
            self.assertEqual(binary.read_text(), "built " + name)
            self.assertTrue(os.access(binary, os.X_OK))
        self.assertFalse((destination / "target/release/codex-read-aloud-linux").exists())
        # Run the copied hooks with only builder files, without source or Cargo.
        checkout = Path(__file__).resolve().parents[2]
        for feature in ["pet-overlay", "mcp-helper-reaper"]:
            feature_dir = destination / "linux-features" / feature
            for script in (checkout / "linux-features" / feature).glob("*.sh"):
                shutil.copy2(script, feature_dir / script.name)
            app = self.root / "app"
            source.run(["bash", feature_dir / "stage.sh"], env={**os.environ,
                "SCRIPT_DIR": str(destination), "INSTALL_DIR": str(app)})
        self.assertEqual((app / ".codex-linux/mcp-helper-reaper/codex-mcp-helper-reaper").read_text(),
                         "built " + names[1])
        self.assertEqual((app / "resources/native/codex-pet-kwin").read_text(), "built " + names[0])
        for feature, relative, name in [
            ("pet-overlay", "linux-features/pet-overlay/kwin-helper/target/release", names[0]),
            ("mcp-helper-reaper", "linux-features/mcp-helper-reaper/reaper/target/release", names[1]),
        ]:
            with self.subTest(feature=feature):
                (self.repo / relative / name).unlink()
                # A stale shared-cache binary must not mask a missing fresh build.
                (shared / name).write_text("stale helper")
                (shared / name).chmod(0o755)
                with self.assertRaisesRegex(source.UpdateError, "Missing compiled source feature helper"):
                    self.updater.stage_desktop_helpers(self.repo, destination, [feature])

    def test_standalone_helper_make_targets_override_inherited_cargo_target(self):
        checkout = Path(__file__).resolve().parents[2]
        features = self.root / "features.json"
        features.write_text(json.dumps({"enabled": ["pet-overlay", "mcp-helper-reaper"]}))
        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        cargo = bin_dir / "cargo"
        cargo.write_text("#!/usr/bin/env python3\nimport os, sys\n"
                         "from pathlib import Path\n"
                         "args = sys.argv[1:]\n"
                         "manifest = args[args.index('--manifest-path') + 1]\n"
                         "target = args[args.index('--target-dir') + 1]\n"
                         "assert target == str(Path(manifest).parent / 'target')\n"
                         "with open(os.environ['CARGO_TEST_LOG'], 'a') as f: f.write(target + '\\n')\n")
        cargo.chmod(0o755)
        log = self.root / "cargo.log"
        source.run(["make", "build-native-feature-helpers"], cwd=checkout, env={**os.environ,
            "CODEX_LINUX_FEATURES_CONFIG": str(features), "CARGO_TEST_LOG": str(log),
            "CARGO_TARGET_DIR": str(self.root / "shared-target"),
            "PATH": str(bin_dir) + os.pathsep + os.environ["PATH"]})
        self.assertEqual(log.read_text().splitlines(), [
            "linux-features/pet-overlay/kwin-helper/target",
            "linux-features/mcp-helper-reaper/reaper/target"])

    def test_cached_source_builder_preserves_catalog_and_provenance_without_disabled_code(self):
        checkout = Path(__file__).resolve().parents[2]
        upstream = source.git(checkout, "rev-parse", "HEAD").stdout.strip()
        features = self.root / "gui-features.json"
        selection = {"enabled": ["community-features-in-gui-settings"]}
        features.write_text(json.dumps(selection))
        spec = {"upstream_ref": "HEAD", "patches": [], "feature_config": str(features)}
        self.config["desktop"] = spec
        identity = {"upstream": upstream, "patches": [], "all_optional_features": False,
                    "feature_hash": hashlib.sha256(json.dumps(selection, sort_keys=True).encode()).hexdigest()}
        source.atomic_json(self.updater.state / "desktop-wrapper.json", {
            "identity": identity, "checkout": str(checkout), "upstream": upstream,
            "built_commit": upstream, "repair_commit": upstream})
        updater = self.updater.cache / "desktop-target/release/codex-update-manager"
        updater.parent.mkdir(parents=True)
        updater.write_text("compiled updater fixture")
        updater.chmod(0o755)
        destination = self.root / "cached-builder"
        with patch.object(self.updater, "source", return_value=(checkout, spec)), \
             patch.object(self.updater, "merge") as merge, patch.object(self.updater, "review") as review, \
             patch.dict(os.environ, {"CODEX_LINUX_FEATURES_CONFIG": str(features)}):
            self.updater.desktop_builder(destination, fetch=False)
        merge.assert_not_called()
        review.assert_not_called()
        feature = destination / "linux-features/community-features-in-gui-settings"
        catalog = json.loads((feature / "catalog.json").read_text())
        self.assertTrue(any(item["id"] == "pet-overlay" and not item["enabled"] for item in catalog["features"]))
        self.assertFalse((destination / "linux-features/pet-overlay").exists())
        self.assertEqual(catalog["sourceCommit"], upstream)
        info = json.loads((destination / ".codex-linux/source-info.json").read_text())
        self.assertEqual(info["commit"], upstream)
        manifest = (destination / ".codex-linux/update-builder-manifest.txt").read_text()
        self.assertIn("target/release/codex-update-manager\n", manifest)

    def test_desktop_core_keeps_bundled_prerelease_and_independent_update_route(self):
        resources = self.root / "app/resources"
        resources.mkdir(parents=True)
        (resources / "app.asar").write_bytes(b"official unchanged asar")
        bundle = self.root / "desktop-release"
        (bundle / "bin").mkdir(parents=True)
        for binary in ["codex", "codex-exec-server", "codex-code-mode-host", "bwrap"]:
            (bundle / "bin" / binary).write_text("patched " + binary)
        self.config["command"] = "/trusted/source updater"
        self.updater.config_path = self.root / "config.json"
        with patch.object(source, "run", return_value=subprocess.CompletedProcess(
                [], 0, stdout="codex-cli 0.178.0-alpha.2\n", stderr="")), \
             patch.object(self.updater, "core", return_value={"bundle": str(bundle)}) as core:
            self.updater.stage_desktop_core(resources, fetch=False)
        core.assert_called_once_with("desktop", "rust-v0.178.0-alpha.2", False)
        self.assertEqual((resources / "app.asar").read_bytes(), b"official unchanged asar")
        hook = (resources.parent / ".codex-linux/source-update-env.sh").read_text()
        self.assertIn("export CODEX_SOURCE_UPDATE_KIND=desktop\n", hook)
        self.assertIn("export CODEX_SOURCE_UPDATE_COMMAND='/trusted/source updater'\n", hook)

    def test_interrupted_cli_promotion_recovers_without_losing_working_install(self):
        install = self.root / "cli-install"
        first, second = self.root / "first", self.root / "second"
        first.mkdir(); second.mkdir()
        self.config.update({"command": "/trusted/codex-source-update",
                            "cli": {"install_root": str(install), "launcher": str(self.root / "bin/codex")}})
        self.updater.install_cli({"bundle": str(first)})
        original = source.atomic_link
        def interrupted(path, target):
            if Path(path).name == "current":
                raise OSError("interrupted")
            original(path, target)
        with patch.object(source, "atomic_link", side_effect=interrupted):
            with self.assertRaises(OSError):
                self.updater.install_cli({"bundle": str(second)})
        self.assertEqual((install / "current").resolve(), first)
        self.updater.install_cli({"bundle": str(second)})
        self.assertEqual((install / "current").resolve(), second)
        self.assertEqual((install / "previous").resolve(), first)
        self.assertFalse((install / "transaction.json").exists())

    def test_interrupted_cli_rollback_recovers_both_pointers_under_install_lock(self):
        install = self.root / "cli-install"
        first, second = self.root / "first", self.root / "second"
        first.mkdir(); second.mkdir()
        self.config.update({"command": "/trusted/codex-source-update",
                            "cli": {"install_root": str(install), "launcher": str(self.root / "bin/codex")}})
        self.updater.install_cli({"bundle": str(first)})
        self.updater.install_cli({"bundle": str(second)})
        original = source.atomic_link

        def interrupted(path, target):
            if Path(path).name == "current":
                raise OSError("interrupted rollback")
            original(path, target)

        with patch.object(source, "atomic_link", side_effect=interrupted), \
             patch.object(source, "lock", wraps=source.lock) as install_lock:
            with self.assertRaisesRegex(OSError, "interrupted rollback"):
                self.updater.rollback_cli()
        install_lock.assert_called_once_with(install / "install.lock")
        self.assertEqual((install / "current").resolve(), second)
        self.assertTrue((install / "transaction.json").exists())
        # Recovery must restore the previous pointer before choosing the retry
        # target; an interrupted swap temporarily points both links at second.
        self.updater.rollback_cli()
        self.assertEqual((install / "current").resolve(), first)
        self.assertEqual((install / "previous").resolve(), second)
        self.assertFalse((install / "transaction.json").exists())

    def test_completed_cli_rollback_journal_is_recovered_before_next_promotion(self):
        install = self.root / "cli-install"
        first, second = self.root / "first", self.root / "second"
        first.mkdir(); second.mkdir()
        self.config.update({"command": "/trusted/codex-source-update",
                            "cli": {"install_root": str(install), "launcher": str(self.root / "bin/codex")}})
        self.updater.install_cli({"bundle": str(first)})
        self.updater.install_cli({"bundle": str(second)})
        source.atomic_json(install / "transaction.json", {
            "old": str(second), "old_previous": str(first), "new": str(first)})
        source.atomic_link(install / "current", first)
        self.updater.install_cli({"bundle": str(first)})
        self.assertEqual((install / "current").resolve(), first)
        self.assertEqual((install / "previous").resolve(), second)
        self.assertFalse((install / "transaction.json").exists())

    def test_environment_drives_model_effort_permissions_and_priority(self):
        default = source.agent_args("/patched/codex", "/checkout", {})
        self.assertIn("gpt-6.1-sol", default)
        self.assertIn('model_reasoning_effort="medium"', default)
        self.assertIn("--dangerously-bypass-approvals-and-sandbox", default)
        custom = source.agent_args("/patched/codex", "/checkout", {
            "CODEX_PATCH_MODEL": "custom", "CODEX_PATCH_EFFORT": "high",
            "CODEX_PATCH_PERMISSIONS": "workspace-write", "CODEX_PATCH_FAST": "1"})
        self.assertIn("custom", custom)
        self.assertIn('model_reasoning_effort="high"', custom)
        self.assertIn("workspace-write", custom)
        self.assertIn('service_tier="priority"', custom)
        self.assertNotIn("--dangerously-bypass-approvals-and-sandbox", custom)

    def test_invalid_routing_fails_before_invoking_codex(self):
        with self.assertRaises(source.UpdateError):
            source.agent_args("codex", "checkout", {"CODEX_PATCH_SERVICE_TIER": "typo"})

    def test_repair_authentication_is_independent_of_community_profile(self):
        env = source.agent_environment({"CODEX_HOME": "/community", "CODEX_SOURCE_UPDATE_KIND": "desktop",
                                        "CODEX_SOURCE_UPDATE_COMMAND": "recursive-update"})
        self.assertEqual(env["CODEX_HOME"], str(Path.home() / ".codex"))
        self.assertNotIn("CODEX_SOURCE_UPDATE_KIND", env)
        self.assertNotIn("CODEX_SOURCE_UPDATE_COMMAND", env)
        self.assertEqual(source.agent_environment({"CODEX_PATCH_HOME": "/repair-account"})["CODEX_HOME"], "/repair-account")

    def test_all_optional_features_respects_dependencies_and_preferred_alternatives(self):
        inventory = [{"id": "shared", "conflicts": ["isolated"]},
                     {"id": "isolated", "conflicts": ["shared"]},
                     {"id": "helper"}, {"id": "feature", "requires": ["helper"]}]
        selection, excluded = source.compatible_features(inventory, ["isolated"])
        self.assertEqual(selection["enabled"], ["feature", "helper", "isolated"])
        self.assertIn("shared", excluded)

    def test_failed_command_keeps_reviewable_log(self):
        log = self.root / "logs/failure.log"
        with self.assertRaises(source.UpdateError):
            source.run(["python3", "-c", "print('build failed'); raise SystemExit(1)"], log=log)
        self.assertIn("build failed", log.read_text())


if __name__ == "__main__":
    unittest.main()
