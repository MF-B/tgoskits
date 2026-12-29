#!/usr/bin/env python3
"""Seal and verify the evidence bundle for a ROCK 4D board regression.

This host-side tool is intentionally independent of a particular probe.  A
manifest binds one run to its kernel commit/image and hashes every file that
the task-specific verifier consumes.  It never talks to a board.
"""
import argparse
import datetime
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parent
SCHEMA = "rock4d-regression-v2"
HEX40 = re.compile(r"[0-9a-f]{40}")
HEX64 = re.compile(r"[0-9a-f]{64}")


class ManifestError(ValueError):
    pass


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def require(condition, message):
    if not condition:
        raise ManifestError(message)


def relative_file(root, name):
    candidate = PurePosixPath(str(name).replace("\\", "/"))
    require(not candidate.is_absolute() and ".." not in candidate.parts,
            f"path escapes trial directory: {name}")
    path = root.joinpath(*candidate.parts)
    require(not path.is_symlink() and path.is_file(), f"expected a regular file: {name}")
    return candidate.as_posix(), path


def snapshot(root, *, ignore=()):
    files = {}
    for path in sorted(root.rglob("*")):
        require(not path.is_symlink(), f"symlink not allowed in evidence: {path.relative_to(root)}")
        if not path.is_file():
            continue
        name = path.relative_to(root).as_posix()
        if name in ignore:
            continue
        files[name] = {"size": path.stat().st_size, "sha256": sha256_file(path)}
    return files


def _utc(value, label):
    try:
        parsed = datetime.datetime.fromisoformat(value.replace("Z", "+00:00"))
    except (TypeError, ValueError) as error:
        raise ManifestError(f"invalid {label}: {error}") from error
    require(parsed.tzinfo is not None, f"{label} needs timezone")
    return parsed


def _input_digest(path):
    path = Path(path)
    require(path.is_file(), f"input does not exist: {path}")
    return {"name": path.name, "size": path.stat().st_size, "sha256": sha256_file(path)}


def seal(root, *, suite, commit, image, console_logs=(), ignore=(), environment=None,
         commands=None, started_utc=None, finished_utc=None, result=None, dtb=(),
         loader=(), model=(), inputs=(), boot_marker="", stages=()):
    root = Path(root).resolve()
    require(root.is_dir(), "trial directory does not exist")
    require(bool(re.fullmatch(r"[a-z0-9][a-z0-9_-]*", suite)), "invalid suite name")
    require(HEX40.fullmatch(commit), "commit must be a full 40-digit lowercase hex id")
    image = Path(image)
    require(image.is_file(), "kernel image does not exist")
    image_sha = sha256_file(image)
    normalized_consoles = []
    for name in console_logs:
        canonical, _ = relative_file(root, name)
        require(canonical not in normalized_consoles, f"duplicate console: {name}")
        normalized_consoles.append(canonical)
    now = datetime.datetime.now(datetime.timezone.utc).isoformat()
    started = started_utc or now
    finished = finished_utc or started
    require(_utc(finished, "finished_utc") >= _utc(started, "started_utc"),
            "finished_utc precedes started_utc")
    run = {
        "environment": environment or {},
        "commands": list(commands or []),
        "started_utc": started,
        "finished_utc": finished,
        "result": result or "not-evaluated",
        "image": {"name": image.name, "size": image.stat().st_size, "sha256": image_sha},
        "dtb": [_input_digest(path) for path in dtb],
        "loaders": [_input_digest(path) for path in loader],
        "models": [_input_digest(path) for path in model],
        "inputs": [_input_digest(path) for path in inputs],
        "boot_marker": boot_marker,
        "stages": list(stages or []),
    }
    return {
        "schema": SCHEMA,
        "suite": suite,
        "created_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "source": {"commit": commit, "image_sha256": image_sha},
        "run": run,
        "console_logs": normalized_consoles,
        "artifacts": snapshot(root, ignore=ignore),
    }


def write_seal(root, output, **kwargs):
    root = Path(root).resolve()
    output = Path(output).resolve()
    require(root in output.parents or output == root / "manifest.json",
            "manifest must be written inside its trial directory")
    require(not output.is_symlink(), "manifest path is a symlink")
    manifest = seal(root, ignore=(output.relative_to(root).as_posix(),), **kwargs)
    output.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return manifest


def verify(root, manifest_path=None):
    root = Path(root).resolve()
    path = Path(manifest_path).resolve() if manifest_path else root / "manifest.json"
    try:
        manifest = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ManifestError(f"invalid manifest: {error}") from error
    require(isinstance(manifest, dict) and manifest.get("schema") == SCHEMA, "unsupported manifest schema")
    require(set(manifest) == {"schema", "suite", "created_utc", "source", "run",
                              "console_logs", "artifacts"},
            "unexpected manifest fields")
    _utc(manifest["created_utc"], "created_utc")
    source = manifest["source"]
    require(isinstance(source, dict) and set(source) == {"commit", "image_sha256"}, "invalid source")
    require(isinstance(source["commit"], str) and HEX40.fullmatch(source["commit"]), "invalid source commit")
    require(isinstance(source["image_sha256"], str) and HEX64.fullmatch(source["image_sha256"]),
            "invalid source image hash")
    run = manifest["run"]
    require(isinstance(run, dict) and set(run) == {
        "environment", "commands", "started_utc", "finished_utc", "result", "image",
        "dtb", "loaders", "models", "inputs", "boot_marker", "stages",
    }, "invalid run metadata")
    require(isinstance(run["environment"], dict), "invalid run environment")
    require(isinstance(run["commands"], list) and all(isinstance(x, str) for x in run["commands"]),
            "invalid run command")
    require(_utc(run["finished_utc"], "finished_utc") >= _utc(run["started_utc"], "started_utc"),
            "finished_utc precedes started_utc")
    require(isinstance(run["result"], str) and run["result"], "missing run result")
    for kind in ("image",):
        record = run[kind]
        require(isinstance(record, dict) and set(record) == {"name", "size", "sha256"},
                f"invalid run {kind}")
        require(isinstance(record["name"], str) and record["name"], f"invalid run {kind} name")
        require(isinstance(record["size"], int) and record["size"] >= 0, f"invalid run {kind} size")
        require(isinstance(record["sha256"], str) and HEX64.fullmatch(record["sha256"]),
                f"invalid run {kind} hash")
    require(run["image"]["sha256"] == source["image_sha256"], "run image hash disagrees with source")
    for kind in ("dtb", "loaders", "models", "inputs"):
        require(isinstance(run[kind], list), f"invalid run {kind}")
        for record in run[kind]:
            require(isinstance(record, dict) and set(record) == {"name", "size", "sha256"},
                    f"invalid run {kind} record")
            require(isinstance(record["name"], str) and record["name"], f"invalid {kind} name")
            require(isinstance(record["size"], int) and record["size"] >= 0, f"invalid {kind} size")
            require(isinstance(record["sha256"], str) and HEX64.fullmatch(record["sha256"]),
                    f"invalid {kind} hash")
    require(isinstance(run["boot_marker"], str), "invalid boot marker")
    require(isinstance(run["stages"], list), "invalid stage records")
    seen_names = set()
    for stage in run["stages"]:
        require(isinstance(stage, dict) and set(stage) == {
            "name", "exit_code", "done_marker", "kernel_start_ns",
            "kernel_end_ns", "transition_count",
        }, "invalid stage record")
        require(isinstance(stage["name"], str) and stage["name"] and stage["name"] not in seen_names,
                "invalid or duplicate stage name")
        seen_names.add(stage["name"])
        require(isinstance(stage["exit_code"], int), "invalid stage exit code")
        require(isinstance(stage["done_marker"], str) and stage["done_marker"], "invalid stage marker")
        for key in ("kernel_start_ns", "kernel_end_ns"):
            require(isinstance(stage[key], int) and stage[key] >= 0, f"invalid stage {key}")
        require(stage["kernel_start_ns"] <= stage["kernel_end_ns"], "reversed stage time range")
        require(isinstance(stage["transition_count"], int) and stage["transition_count"] > 0,
                "invalid stage transition count")
    require(isinstance(manifest["console_logs"], list), "invalid console list")
    for name in manifest["console_logs"]:
        require(isinstance(name, str), "console name must be a string")
        relative_file(root, name)
    saved = manifest.get("artifacts")
    require(isinstance(saved, dict) and saved, "manifest has no artifacts")
    for name, record in saved.items():
        require(isinstance(name, str), "artifact name must be a string")
        candidate = PurePosixPath(name.replace("\\", "/"))
        require(not candidate.is_absolute() and ".." not in candidate.parts,
                f"path escapes trial directory: {name}")
        require(isinstance(record, dict) and set(record) == {"size", "sha256"}, f"invalid record {name}")
        require(isinstance(record["size"], int) and record["size"] >= 0, f"invalid size {name}")
        require(isinstance(record["sha256"], str) and HEX64.fullmatch(record["sha256"]),
                f"invalid digest {name}")
    actual = snapshot(root, ignore=(path.relative_to(root).as_posix()
                                    if root in path.parents else path.name,))
    missing = sorted(set(saved) - set(actual))
    extra = sorted(set(actual) - set(saved))
    require(not missing, f"missing artifacts: {missing}")
    require(not extra, f"unexpected artifacts: {extra}")
    for name in sorted(saved):
        require(actual[name] == saved[name], f"modified artifact: {name}")
    require(set(manifest["console_logs"]) <= set(saved), "console log is not a sealed artifact")
    return manifest


def _sealed_console_paths(root, manifest, supplied):
    if supplied is None:
        names = list(manifest["console_logs"])
    else:
        names = []
        for raw in supplied:
            candidate = Path(raw)
            path = candidate.resolve() if candidate.is_absolute() else (root / candidate).resolve()
            require(root in path.parents, f"console log is outside trial directory: {raw}")
            names.append(path.relative_to(root).as_posix())
    require(names, "manifest has no sealed console log")
    require(names == manifest["console_logs"],
            "console logs do not match sealed files and order")
    require(len(set(names)) == len(names), "duplicate console log")
    return [str(root / name) for name in names]


def _sealed_input_path(root, manifest, raw, *, directory, root_relative=False):
    candidate = Path(raw)
    if candidate.is_absolute():
        path = candidate.resolve()
    elif root_relative:
        path = (root / candidate).resolve()
    else:
        from_cwd = candidate.resolve()
        path = from_cwd if from_cwd.exists() and root in from_cwd.parents else (root / candidate).resolve()
    require(root in path.parents or path == root,
            f"input is outside trial directory: {raw}")
    if directory:
        require(path.is_dir(), f"expected a sealed directory: {raw}")
        for item in path.rglob("*"):
            require(not item.is_symlink(), f"symlink not allowed in sealed input: {item}")
            if item.is_file():
                name = item.relative_to(root).as_posix()
                require(name in manifest["artifacts"], f"unsealed input: {name}")
    else:
        require(path.is_file(), f"expected a sealed file: {raw}")
        name = path.relative_to(root).as_posix()
        require(name in manifest["artifacts"], f"unsealed input: {name}")
    return path


def check_task8(args):
    root = Path(args.root).resolve()
    manifest = verify(root, args.manifest)
    require(manifest["suite"] == "task8", "manifest is not for task8")
    manifest_path = Path(args.manifest).resolve() if args.manifest else root / "manifest.json"
    run = manifest["run"]
    require(run["result"] == "PASS", f"task8 run result is {run['result']!r}, not PASS")
    require(bool(run["environment"]), "missing run environment")
    require(bool(run["commands"]), "missing run commands")
    for kind in ("dtb", "loaders", "models", "inputs"):
        require(bool(run[kind]), f"missing run {kind} digests")
    require(bool(run["boot_marker"]), "missing run boot marker")
    require(bool(run["stages"]), "missing run stages")
    require([stage["name"] for stage in run["stages"]] == ["compare", "cycle", "placement"],
            "task8 PASS requires compare, cycle and placement stages")
    for stage in run["stages"]:
        require(stage["exit_code"] == 0, f"task8 stage {stage['name']} failed with {stage['exit_code']}")
        require(stage["done_marker"] == f"PR65_{stage['name'].upper()}_RC={stage['exit_code']}",
                f"invalid task8 stage marker for {stage['name']}")
    require(sum(stage["transition_count"] for stage in run["stages"]) == 15,
            "task8 PASS requires 15 recorded transitions")
    require(args.placement is not None, "task8 PASS requires --placement")
    command = [sys.executable, "-B", str(ROOT / "task8" / "check_board.py"), str(root)]
    for flag, value, directory in (("--repeat", args.repeat, True),
                                   ("--placement", args.placement, True)):
        if value:
            path = _sealed_input_path(root, manifest, value, directory=directory)
            command.extend([flag, str(path)])
    command.append("--console")
    command.extend(_sealed_console_paths(root, manifest, args.console))
    command.extend(["--manifest", str(manifest_path)])
    return subprocess.call(command)


def _verified_manifest(root, manifest_path, suite):
    manifest = verify(root, manifest_path)
    require(manifest["suite"] == suite, f"manifest is not for {suite}")
    return manifest


def check_task7(args):
    _verified_manifest(args.root, args.manifest, "task7")
    command = [sys.executable, "-B", str(ROOT / "task7" / "verify.py"), str(args.root)]
    if args.require_hardware:
        command.append("--require-hardware")
    return subprocess.call(command)


def check_task9(args):
    root = Path(args.root).resolve()
    manifest = _verified_manifest(root, args.manifest, "task9")
    command = [sys.executable, "-B", str(ROOT.parent / "rock-4d-vdpu383" / "replay.py"),
               "--results", str(root)]
    if args.cases:
        path = _sealed_input_path(root, manifest, args.cases, directory=True)
        command.extend(["--cases", str(path)])
    if args.require_health:
        command.append("--require-health")
    return subprocess.call(command)


def parser():
    result = argparse.ArgumentParser(description=__doc__)
    commands = result.add_subparsers(dest="command", required=True)
    seal_parser = commands.add_parser("seal", help="seal a trial's raw evidence")
    seal_parser.add_argument("root", type=Path)
    seal_parser.add_argument("--suite", required=True)
    seal_parser.add_argument("--commit", required=True)
    seal_parser.add_argument("--image", type=Path, required=True)
    seal_parser.add_argument("--console", action="append", default=[])
    seal_parser.add_argument("--environment", action="append", default=[], metavar="KEY=VALUE")
    seal_parser.add_argument("--command", dest="run_commands", action="append", default=[])
    seal_parser.add_argument("--started-utc")
    seal_parser.add_argument("--finished-utc")
    seal_parser.add_argument("--result")
    seal_parser.add_argument("--dtb", action="append", default=[], type=Path)
    seal_parser.add_argument("--loader", action="append", default=[], type=Path)
    seal_parser.add_argument("--model", action="append", default=[], type=Path)
    seal_parser.add_argument("--input", action="append", default=[], type=Path)
    seal_parser.add_argument("--run-record", type=Path)
    seal_parser.add_argument("--output", type=Path)
    verify_parser = commands.add_parser("verify", help="verify every sealed file")
    verify_parser.add_argument("root", type=Path)
    verify_parser.add_argument("--manifest", type=Path)
    check_parser = commands.add_parser("check-task8", help="verify a manifest then the task8 evidence")
    check_parser.add_argument("root", type=Path)
    check_parser.add_argument("--repeat", type=Path)
    check_parser.add_argument("--placement", type=Path)
    check_parser.add_argument("--console", type=Path, nargs="+")
    check_parser.add_argument("--manifest", type=Path)
    for task in ("task7", "task9"):
        task_parser = commands.add_parser(f"check-{task}", help=f"verify a manifest then {task} evidence")
        task_parser.add_argument("root", type=Path)
        task_parser.add_argument("--manifest", type=Path)
        if task == "task7":
            task_parser.add_argument("--require-hardware", action="store_true")
        else:
            task_parser.add_argument("--cases", type=Path)
            task_parser.add_argument("--require-health", action="store_true")
    return result


if __name__ == "__main__":
    arguments = parser().parse_args()
    try:
        if arguments.command == "seal":
            target = arguments.output or arguments.root / "manifest.json"
            environment = {}
            for entry in arguments.environment:
                key, separator, value = entry.partition("=")
                require(bool(separator and key), f"invalid environment entry: {entry}")
                environment[key] = value
            boot_marker = ""
            stages = []
            if arguments.run_record:
                try:
                    record = json.loads(arguments.run_record.read_text(encoding="utf-8"))
                except (OSError, json.JSONDecodeError) as error:
                    raise ManifestError(f"invalid run record: {error}") from error
                require(isinstance(record, dict) and set(record) == {"boot_marker", "stages"},
                        "invalid run record fields")
                boot_marker = record["boot_marker"]
                stages = record["stages"]
            manifest = write_seal(arguments.root, target, suite=arguments.suite,
                                  commit=arguments.commit, image=arguments.image,
                                  console_logs=arguments.console, environment=environment,
                                  commands=arguments.run_commands or [str(x) for x in sys.argv],
                                  started_utc=arguments.started_utc,
                                  finished_utc=arguments.finished_utc,
                                  result=arguments.result, dtb=arguments.dtb,
                                  loader=arguments.loader, model=arguments.model,
                                  inputs=arguments.input, boot_marker=boot_marker,
                                  stages=stages)
            print(f"PASS sealed {len(manifest['artifacts'])} artifacts -> {target}")
        elif arguments.command == "verify":
            manifest = verify(arguments.root, arguments.manifest)
            print(f"PASS manifest {manifest['suite']} {manifest['source']['commit']} "
                  f"{len(manifest['artifacts'])} artifacts")
        elif arguments.command == "check-task8":
            raise SystemExit(check_task8(arguments))
        elif arguments.command == "check-task7":
            raise SystemExit(check_task7(arguments))
        else:
            raise SystemExit(check_task9(arguments))
    except ManifestError as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
