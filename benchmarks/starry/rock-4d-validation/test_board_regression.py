import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import board_regression as regression


class ManifestTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "trial"
        self.root.mkdir()
        (self.root / "fixeda.log").write_text("META fixeda A 1 61 soak\nEND 0 0 61\n", encoding="utf-8")
        (self.root / "console.txt").write_text("rknpu load ...\n", encoding="utf-8")
        self.image = Path(self.temp.name) / "image.bin"
        self.image.write_bytes(b"kernel image")

    def seal(self, **changes):
        options = dict(suite="task8", commit="a" * 40, image=self.image, console_logs=["console.txt"])
        options.update(changes)
        return regression.write_seal(self.root, self.root / "manifest.json", **options)

    def complete8(self, **changes):
        placement = self.root / "placement"
        placement.mkdir(exist_ok=True)
        (placement / "same-active.opp").write_text("OPP\n", encoding="utf-8")
        options = dict(
            environment={"board": "ROCK 4D", "os": "StarryOS"},
            commands=["sh compare.sh; sh cycle.sh; sh placement.sh"],
            result="PASS", dtb=[self.image], loader=[self.image], model=[self.image],
            inputs=[self.root / "fixeda.log"], boot_marker="BOOT_MARKER",
            stages=[
                {"name": "compare", "exit_code": 0, "done_marker": "PR65_COMPARE_RC=0",
                 "kernel_start_ns": 0, "kernel_end_ns": 10, "transition_count": 5},
                {"name": "cycle", "exit_code": 0, "done_marker": "PR65_CYCLE_RC=0",
                 "kernel_start_ns": 11, "kernel_end_ns": 20, "transition_count": 6},
                {"name": "placement", "exit_code": 0, "done_marker": "PR65_PLACEMENT_RC=0",
                 "kernel_start_ns": 21, "kernel_end_ns": 30, "transition_count": 4},
            ],
        )
        options.update(changes)
        return self.seal(**options)

    @staticmethod
    def task8_args(root, **changes):
        options = dict(root=root, manifest=None, repeat=None, placement=root / "placement",
                       console=None)
        options.update(changes)
        return SimpleNamespace(**options)

    def test_round_trip_seals_console_and_all_trial_files(self):
        manifest = self.seal()
        self.assertEqual(manifest["schema"], "rock4d-regression-v2")
        self.assertEqual(manifest["console_logs"], ["console.txt"])
        self.assertEqual(set(manifest["artifacts"]), {"fixeda.log", "console.txt"})
        self.assertEqual(regression.verify(self.root)["source"]["commit"], "a" * 40)

    def test_run_metadata_and_digests_are_recorded_and_required(self):
        files = {}
        for name in ("board.dtb", "loader.bin", "mobile.rknn", "frame.bin"):
            path = Path(self.temp.name) / name
            path.write_bytes(name.encode())
            files[name] = path
        manifest = self.seal(environment={"kernel": "StarryOS", "board": "ROCK 4D"},
                             commands=["python3 bench.py --fixed"], result="PASS",
                             started_utc="2026-12-25T00:00:00+00:00",
                             finished_utc="2026-12-25T00:01:30+00:00",
                             dtb=[files["board.dtb"]], loader=[files["loader.bin"]],
                             model=[files["mobile.rknn"]], inputs=[files["frame.bin"]])
        run = regression.verify(self.root)["run"]
        self.assertEqual(run["environment"]["board"], "ROCK 4D")
        self.assertEqual(run["commands"], ["python3 bench.py --fixed"])
        self.assertEqual(run["result"], "PASS")
        self.assertEqual(run["image"]["sha256"], manifest["source"]["image_sha256"])
        for key in ("dtb", "loaders", "models", "inputs"):
            self.assertEqual(run[key][0]["sha256"],
                             regression.sha256_file(files[
                                 {"dtb": "board.dtb", "loaders": "loader.bin",
                                  "models": "mobile.rknn", "inputs": "frame.bin"}[key]]))
        manifest = self.seal(result="")
        self.assertEqual(manifest["run"]["result"], "not-evaluated")
        manifest["run"].pop("environment")
        (self.root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        with self.assertRaisesRegex(regression.ManifestError, "invalid run metadata"):
            regression.verify(self.root)

    def test_changed_or_missing_file_is_rejected(self):
        self.seal()
        (self.root / "fixeda.log").write_text("changed\n", encoding="utf-8")
        with self.assertRaisesRegex(regression.ManifestError, "modified artifact"):
            regression.verify(self.root)
        (self.root / "fixeda.log").unlink()
        with self.assertRaisesRegex(regression.ManifestError, "missing artifacts"):
            regression.verify(self.root)

    def test_unlisted_or_symlink_artifact_is_rejected(self):
        self.seal()
        (self.root / "extra.log").write_text("not sealed\n", encoding="utf-8")
        with self.assertRaisesRegex(regression.ManifestError, "unexpected artifacts"):
            regression.verify(self.root)
        (self.root / "extra.log").unlink()
        (self.root / "link").symlink_to(self.root / "console.txt")
        with self.assertRaisesRegex(regression.ManifestError, "symlink not allowed"):
            regression.verify(self.root)

    def test_escape_paths_and_invalid_metadata_are_rejected(self):
        with self.assertRaisesRegex(regression.ManifestError, "escapes trial"):
            self.seal(console_logs=["../console.txt"])
        with self.assertRaisesRegex(regression.ManifestError, "40-digit"):
            self.seal(commit="abc")
        bad = self.seal()
        bad["artifacts"]["../outside"] = {"size": 0, "sha256": "0" * 64}
        (self.root / "manifest.json").write_text(json.dumps(bad), encoding="utf-8")
        with self.assertRaisesRegex(regression.ManifestError, "escapes trial"):
            regression.verify(self.root)

    def test_task7_and_task9_dispatch_after_manifest_verification(self):
        self.seal(suite="task7")
        args7 = SimpleNamespace(root=self.root, manifest=None, require_hardware=True)
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            self.assertEqual(regression.check_task7(args7), 0)
            command = call.call_args.args[0]
            self.assertTrue(command[2].endswith("task7/verify.py"))
            self.assertEqual(command[-1], "--require-hardware")
        (self.root / "fixeda.log").write_text("changed\n", encoding="utf-8")
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            with self.assertRaises(regression.ManifestError):
                regression.check_task7(args7)
            call.assert_not_called()
        cases = self.root / "cases"
        cases.mkdir()
        (cases / "clip.h264").write_bytes(b"sealed case")
        self.seal(suite="task9")
        args9 = SimpleNamespace(root=self.root, manifest=None, cases=cases,
                                require_health=True)
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            self.assertEqual(regression.check_task9(args9), 0)
            command = call.call_args.args[0]
            self.assertTrue(command[2].endswith("rock-4d-vdpu383/replay.py"))
            self.assertEqual(command[-1], "--require-health")

    def test_cli_default_manifest_and_suite_are_mandatory_before_dispatch(self):
        self.seal(suite="task7")
        args8 = self.task8_args(self.root)
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            with self.assertRaisesRegex(regression.ManifestError, "not for task8"):
                regression.check_task8(args8)
            call.assert_not_called()
        self.complete8()
        new_log = self.root / "console.txt"
        new_log.write_text("changed\n", encoding="utf-8")
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            with self.assertRaisesRegex(regression.ManifestError, "modified artifact"):
                regression.check_task8(args8)
            call.assert_not_called()
        new_log.unlink()
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            with self.assertRaises(regression.ManifestError):
                regression.check_task8(args8)
            call.assert_not_called()

    def test_console_is_resolved_from_trial_root_and_order_must_match(self):
        first = self.root / "one.txt"
        second = self.root / "two.txt"
        first.write_text("first\n", encoding="utf-8")
        second.write_text("second\n", encoding="utf-8")
        self.complete8(console_logs=["one.txt", "two.txt"])
        outside = Path(self.temp.name) / "two.txt"
        outside.write_text("other run\n", encoding="utf-8")
        args = self.task8_args(self.root, console=["two.txt", "one.txt"])
        from contextlib import chdir
        with chdir(self.temp.name):
            with self.assertRaisesRegex(regression.ManifestError, "files and order"):
                regression.check_task8(args)
        args.console = ["one.txt", "two.txt"]
        with chdir(self.temp.name):
            with patch.object(regression.subprocess, "call", return_value=0) as call:
                self.assertEqual(regression.check_task8(args), 0)
                command = call.call_args.args[0]
                index = command.index("--console")
                manifest_index = command.index("--manifest")
                self.assertEqual(command[index + 1:manifest_index], [str(first), str(second)])
        args.console = [self.root / "one.txt", self.root / "two.txt"]
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            self.assertEqual(regression.check_task8(args), 0)
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            args.console = None
            self.assertEqual(regression.check_task8(args), 0)
            command = call.call_args.args[0]
            index = command.index("--console")
            manifest_index = command.index("--manifest")
            self.assertEqual(command[index:manifest_index],
                             ["--console", str(first), str(second)])

    def test_extra_inputs_must_be_inside_and_sealed(self):
        cases = self.root / "cases"
        cases.mkdir()
        (cases / "clip.h264").write_bytes(b"sealed")
        self.seal(suite="task9")
        outside = Path(self.temp.name) / "outside-cases"
        outside.mkdir()
        (outside / "clip.h264").write_bytes(b"unsealed")
        args = SimpleNamespace(root=self.root, manifest=None, cases=outside,
                               require_health=False)
        with self.assertRaisesRegex(regression.ManifestError, "outside trial"):
            regression.check_task9(args)
        self.complete8()
        args8 = self.task8_args(self.root, repeat=outside)
        with self.assertRaisesRegex(regression.ManifestError, "outside trial"):
            regression.check_task8(args8)

    def test_task8_acceptance_rejects_incomplete_or_failed_records(self):
        changes = [
            ({"environment": {}}, "missing run environment"),
            ({"commands": []}, "missing run commands"),
            ({"dtb": []}, "missing run dtb"),
            ({"loader": []}, "missing run loaders"),
            ({"model": []}, "missing run models"),
            ({"inputs": []}, "missing run inputs"),
            ({"result": "FAIL"}, "not PASS"),
            ({"result": "not-evaluated"}, "not PASS"),
            ({"boot_marker": ""}, "missing run boot marker"),
            ({"stages": []}, "missing run stages"),
        ]
        for override, message in changes:
            with self.subTest(override=override):
                self.complete8(**override)
                args = self.task8_args(self.root)
                with self.assertRaisesRegex(regression.ManifestError, message):
                    regression.check_task8(args)
        # Every field is present, but one phase reported a non-zero exit code.
        bad = self.complete8()
        stages = json.loads(json.dumps(bad["run"]["stages"]))
        stages[2]["exit_code"] = 1
        stages[2]["done_marker"] = "PR65_PLACEMENT_RC=1"
        self.complete8(stages=stages)
        with self.assertRaisesRegex(regression.ManifestError, "stage placement failed"):
            regression.check_task8(self.task8_args(self.root))

    def test_task8_complete_record_dispatches_with_manifest(self):
        self.complete8()
        args = self.task8_args(self.root, console=["console.txt"])
        with patch.object(regression.subprocess, "call", return_value=0) as call:
            self.assertEqual(regression.check_task8(args), 0)
            command = call.call_args.args[0]
            self.assertIn("--manifest", command)
            self.assertIn("--placement", command)

    def test_run_record_cli_round_trip_and_validation(self):
        record = {
            "boot_marker": "PR65_REBOOT_NOW",
            "stages": [{"name": "compare", "exit_code": 0,
                        "done_marker": "PR65_COMPARE_RC=0", "kernel_start_ns": 1,
                        "kernel_end_ns": 2, "transition_count": 5}],
        }
        path = self.root / "run-record.json"
        path.write_text(json.dumps(record), encoding="utf-8")
        manifest = self.seal(boot_marker=record["boot_marker"], stages=record["stages"])
        self.assertEqual(manifest["run"]["boot_marker"], "PR65_REBOOT_NOW")
        self.assertEqual(manifest["run"]["stages"], record["stages"])
        bad = json.loads(path.read_text())
        bad["stages"][0]["kernel_start_ns"] = 20
        path.write_text(json.dumps(bad), encoding="utf-8")
        self.seal(boot_marker=bad["boot_marker"], stages=bad["stages"])
        with self.assertRaisesRegex(regression.ManifestError, "reversed stage time range"):
            regression.verify(self.root)


if __name__ == "__main__":
    unittest.main()
