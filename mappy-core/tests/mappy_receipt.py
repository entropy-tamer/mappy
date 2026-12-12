#!/usr/bin/env python3
"""Write a project-receipt/v1 receipt for one mappy test run.

Usage:
    python3 mappy-core/tests/mappy_receipt.py [--test properties]
        [--out DIR] [--timeout SECONDS] [--force]

Runs `cargo test -p mappy-core --test <name>` from the repo root, parses the
libtest summary, and writes `target/mappy-receipts/<date>-<commit>.json` plus
the captured output as a sibling `.log`. The receipt is written even when the
run fails; `result.class`, `denominator.accepted` and `artifact_paths` then
describe the failure instead of a pass.

The shape is the shared one from the projects note: identity, arm, denominator,
result. The arm names the toolchain (rustc), the runner (cargo), the generator
(proptest version from Cargo.lock), the checked-in regression seed, and a
config hash over Cargo.lock, the test source and its regression file.
`model` and `quantization` are the literal string `none`: mappy is code-only.

The case denominator is derived: libtest reports test functions, not proptest
cases, so `n` is `properties_run * CASES` where CASES is the constant in the
test source and every passing property runs exactly that many cases. The
`counted` string says so; nothing is counted that the run did not execute.

Receipts are write-once: an existing receipt at the same date and commit is
kept unless --force is given.
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import re
import subprocess
import sys
import time
from pathlib import Path

SCHEMA = "project-receipt/v1"
PROJECT = "mappy"
REPO = "kade/mappy"
ROOT = Path(__file__).resolve().parents[2]
RECEIPT_DIR = ROOT / "target" / "mappy-receipts"

CASES_RE = re.compile(r"const CASES: u32 = ([0-9_]+);")
TEST_RESULT_RE = re.compile(
    r"test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored"
)
PROPTEST_PKG_RE = re.compile(
    r'\[\[package\]\]\s+name = "proptest"\s+version = "([^"]+)"'
)


def git(*args: str) -> str:
    return subprocess.check_output(
        ["git", "-C", str(ROOT), *args], text=True
    ).strip()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def cargo_version() -> str:
    out = subprocess.check_output(["cargo", "--version"], text=True)
    match = re.search(r"cargo (\d+\.\d+\.\d+)", out)
    return match.group(1) if match else out.strip()


def rustc_version() -> str:
    return subprocess.check_output(["rustc", "--version"], text=True).strip()


def proptest_version() -> str:
    lock = ROOT / "Cargo.lock"
    if not lock.exists():
        return "not-recorded"
    match = PROPTEST_PKG_RE.search(lock.read_text(encoding="utf-8"))
    return match.group(1) if match else "not-recorded"


def config_hash(test: str) -> tuple[str, list[str]]:
    """Hash the lockfile, the test source and its regression seeds."""
    inputs = [
        "Cargo.toml",
        "Cargo.lock",
        "mappy-core/Cargo.toml",
        f"mappy-core/tests/{test}.rs",
        f"mappy-core/tests/{test}.proptest-regressions",
    ]
    digest = hashlib.sha256()
    for rel in inputs:
        path = ROOT / rel
        file_hash = sha256_file(path) if path.exists() else "absent"
        digest.update(f"{rel}\0{file_hash}\n".encode())
    return f"sha256:{digest.hexdigest()}", inputs


def cases_per_property(test: str) -> int:
    source = ROOT / "mappy-core" / "tests" / f"{test}.rs"
    if not source.exists():
        return 1
    match = CASES_RE.search(source.read_text(encoding="utf-8"))
    return int(match.group(1).replace("_", "")) if match else 1


def run_suite(test: str, timeout: float) -> tuple[list[str], str, int | None, bool, int]:
    argv = ["cargo", "test", "-p", "mappy-core", "--test", test]
    started = time.monotonic()
    timed_out = False
    try:
        proc = subprocess.run(
            argv,
            cwd=ROOT,
            text=True,
            capture_output=True,
            timeout=timeout,
            check=False,
        )
        output = proc.stdout + proc.stderr
        code: int | None = proc.returncode
    except subprocess.TimeoutExpired as exc:
        timed_out = True
        code = None
        stdout = exc.stdout or ""
        stderr = exc.stderr or ""
        if isinstance(stdout, bytes):
            stdout = stdout.decode(errors="replace")
        if isinstance(stderr, bytes):
            stderr = stderr.decode(errors="replace")
        output = stdout + stderr
    duration_ms = int((time.monotonic() - started) * 1000)
    return argv, output, code, timed_out, duration_ms


def summarize(output: str) -> tuple[str, int, int, int] | None:
    matches = TEST_RESULT_RE.findall(output)
    if not matches:
        return None
    status, passed, failed, ignored = matches[-1]
    return status, int(passed), int(failed), int(ignored)


def witness(output: str) -> str:
    lines = [line.strip() for line in output.splitlines()]
    for prefix in ("Test failed:", "minimal failing input:"):
        for line in lines:
            if line.startswith(prefix):
                return line
    return next((line for line in reversed(lines) if line), "no witness captured")


def relative(path: Path) -> str:
    return path.relative_to(ROOT).as_posix()


def build_receipt(test: str, timeout: float) -> tuple[dict, Path, Path]:
    commit = git("rev-parse", "HEAD")
    dirty = bool(git("status", "--porcelain"))
    date = datetime.date.today().isoformat()
    short = commit[:7]

    argv, output, code, timed_out, duration_ms = run_suite(test, timeout)
    summary = summarize(output)

    receipt_dir = RECEIPT_DIR
    receipt_dir.mkdir(parents=True, exist_ok=True)
    receipt_path = receipt_dir / f"{date}-{short}.json"
    log_path = receipt_dir / f"{date}-{short}.log"
    log_path.write_text(output, encoding="utf-8")

    cases = cases_per_property(test)
    hashed, hash_inputs = config_hash(test)
    regression = f"mappy-core/tests/{test}.proptest-regressions"

    if summary is None:
        passed = failed = ignored = 0
        properties = 0
        cargo_summary = "no libtest summary"
    else:
        _, passed, failed, ignored = summary
        properties = passed + failed
        cargo_summary = (
            f"{summary[0]}. {passed} passed; {failed} failed; {ignored} ignored"
        )

    if timed_out:
        result_class = "timeout"
        n = max(1, passed * cases)
        counted = (
            f"generated cases: {passed} completed properties x CASES={cases} "
            f"before the {timeout:g}s timeout"
        )
    elif summary is None:
        result_class = "error"
        n = max(1, cases)
        counted = f"no cases counted: {cargo_summary}"
    elif failed or summary[0] != "ok":
        result_class = "fail"
        n = max(1, properties * cases)
        counted = (
            f"generated cases: {properties} properties x CASES={cases}; "
            f"{passed} passed properties accepted, {failed} failed property excluded"
        )
    else:
        result_class = "pass"
        n = max(1, properties * cases)
        counted = (
            f"generated cases across {properties} properties "
            f"(CASES={cases} each, all passed)"
        )
    accepted = passed * cases

    artifact_paths: list[str] = []
    if result_class == "fail":
        regression_file = ROOT / regression
        artifact_paths = [regression if regression_file.exists() else relative(log_path)]

    result = {
        "class": result_class,
        "oracle": f"proptest property assertions in mappy-core/tests/{test}.rs",
        "canary": "absent",
        "artifact_paths": artifact_paths,
        "duration_ms": duration_ms,
    }
    if result_class == "fail":
        result["witness"] = witness(output)
        result["classification"] = "assertion"
    elif result_class == "timeout":
        result["classification"] = "timeout"

    receipt = {
        "schema": SCHEMA,
        "receipt_id": f"{PROJECT}-{short}-{test}-{date}",
        "project": PROJECT,
        "repo": REPO,
        "commit": commit,
        "dirty": dirty,
        "date": date,
        "command": argv,
        "cwd": ".",
        "command_path": f"mappy-core/tests/{test}.rs",
        "scratch": False,
        "arm": {
            "runner": "cargo test",
            "runner_version": cargo_version(),
            "generator": "proptest",
            "generator_version": proptest_version(),
            "seed": f"checked-in: {regression}",
            "toolchain": rustc_version(),
            "model": "none",
            "quantization": "none",
            "config_hash": hashed,
        },
        "denominator": {
            "unit": "case",
            "n": n,
            "accepted": accepted,
            "counted": counted,
        },
        "result": result,
        "extensions": {
            "receipt_path": relative(receipt_path),
            "log_path": relative(log_path),
            "cases_per_property": cases,
            "properties_run": properties,
            "properties_passed": passed,
            "properties_failed": failed,
            "properties_ignored": ignored,
            "cargo_summary": cargo_summary,
            "config_hash_inputs": hash_inputs,
        },
    }
    return receipt, receipt_path, log_path


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--test", default="properties", help="integration test target")
    parser.add_argument("--timeout", type=float, default=1800.0, help="run timeout")
    parser.add_argument("--force", action="store_true", help="overwrite a receipt")
    args = parser.parse_args(argv[1:])

    receipt, receipt_path, log_path = build_receipt(args.test, args.timeout)
    payload = json.dumps(receipt, indent=2) + "\n"
    if receipt_path.exists() and not args.force:
        if receipt_path.read_text(encoding="utf-8") == payload:
            print(f"unchanged {relative(receipt_path)}")
            return 0
        print(
            f"refusing to overwrite {relative(receipt_path)}: receipts are "
            "write-once (pass --force to replace)",
            file=sys.stderr,
        )
        return 1
    receipt_path.write_text(payload, encoding="utf-8")
    print(relative(receipt_path))
    print(relative(log_path))
    print(
        f"{receipt['result']['class']} "
        f"{receipt['denominator']['accepted']}/{receipt['denominator']['n']} "
        f"{receipt['denominator']['unit']}"
    )
    return 0 if receipt["result"]["class"] == "pass" else 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
