#!/usr/bin/env python3
from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

REPO_ROOT = Path(__file__).resolve().parent.parent
# Dependency order: each crate's internal dependencies come before it.
DEFAULT_CRATES = [
    "d1v-api",
    "d1v-proto",
    "d1v-core",
    "d1v-store",
    "d1v-tasks",
    "d1v-tools",
    "d1v-agent",
    "d1v-daemon",
    "d1v-chrome",
    "d1v-cli",
]
PUBLISH_TIMEOUT_SECONDS = 300
PUBLISH_POLL_SECONDS = 5
# crates.io limits how fast an account may publish new crates (a burst, then roughly one
# every ten minutes) and answers 429 with the time to try again. We wait until then.
RATE_LIMIT_RETRIES = 12
RATE_LIMIT_MARGIN_SECONDS = 5
RATE_LIMIT_PATTERN = re.compile(r"429 Too Many Requests.*?try again after ([^.]+? GMT)", re.S)


def rate_limit_retry_at(output: str) -> datetime | None:
    """The time crates.io asked us to retry at, if `output` is a rate-limit refusal."""
    match = RATE_LIMIT_PATTERN.search(output)
    if match is None:
        return None
    try:
        return parsedate_to_datetime(match.group(1))
    except (TypeError, ValueError):
        return None


def utc_now() -> datetime:
    return datetime.now(timezone.utc)


@dataclass(frozen=True)
class Crate:
    name: str
    version: str

    @property
    def download_url(self) -> str:
        return f"https://static.crates.io/crates/{self.name}/{self.version}/download"

    def is_published(self) -> bool:
        try:
            with urlopen(Request(self.download_url, method="HEAD")):
                return True
        except HTTPError as error:
            match error.code:
                case 403 | 404:
                    return False
                case _:
                    raise RuntimeError(
                        f"failed to check {self.name} {self.version} at {self.download_url}"
                    ) from error


class Publisher:
    def __init__(self, root: Path, dry_run: bool, no_verify: bool = False) -> None:
        self.root = root
        self.dry_run = dry_run
        self.no_verify = no_verify

    def resolve(self, names: list[str]) -> list[Crate]:
        output = subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=self.root,
            text=True,
        )
        crates = {
            pkg["name"]: Crate(name=pkg["name"], version=pkg["version"])
            for pkg in json.loads(output)["packages"]
        }

        try:
            return [crates[name] for name in names]
        except KeyError as error:
            raise RuntimeError(f"package not found in cargo metadata: {error.args[0]}") from error

    def publish(self, crate: Crate) -> None:
        command = ["cargo", "publish", "-p", crate.name, "--locked"]
        if self.dry_run:
            command.append("--dry-run")
        if self.no_verify:
            command.append("--no-verify")

        for attempt in range(RATE_LIMIT_RETRIES + 1):
            print(f"Running: {' '.join(command)}", flush=True)
            returncode, output = self.run_command(command)
            if returncode == 0:
                return
            retry_at = rate_limit_retry_at(output)
            if retry_at is None or attempt == RATE_LIMIT_RETRIES:
                raise subprocess.CalledProcessError(returncode, command)
            if crate.is_published():
                # The upload went through even though cargo reported an error.
                return
            delay = max(0.0, (retry_at - utc_now()).total_seconds()) + RATE_LIMIT_MARGIN_SECONDS
            print(
                f"crates.io rate limit: retrying {crate.name} in {delay:.0f}s "
                f"(after {retry_at.isoformat()}).",
                flush=True,
            )
            time.sleep(delay)

    def run_command(self, command: list[str]) -> tuple[int, str]:
        """Run `command`, echoing its stderr as it arrives, and return its status and stderr."""
        process = subprocess.Popen(
            command, cwd=self.root, stderr=subprocess.PIPE, text=True, bufsize=1
        )
        assert process.stderr is not None
        lines = []
        for line in process.stderr:
            sys.stderr.write(line)
            lines.append(line)
        return process.wait(), "".join(lines)

    def wait_until_published(
        self,
        crate: Crate,
        *,
        timeout_seconds: float = PUBLISH_TIMEOUT_SECONDS,
        poll_seconds: float = PUBLISH_POLL_SECONDS,
    ) -> None:
        deadline = time.monotonic() + timeout_seconds
        while not crate.is_published():
            if time.monotonic() >= deadline:
                raise RuntimeError(
                    f"timed out waiting for {crate.name} {crate.version} on crates.io"
                )
            print(
                f"Waiting for {crate.name} {crate.version} to become downloadable...",
                flush=True,
            )
            time.sleep(poll_seconds)

        print(f"Available on crates.io: {crate.name} {crate.version}.")

    def run(self, names: list[str]) -> None:
        if self.dry_run:
            print("Dry run: cargo publish will be invoked with --dry-run.")

        published = 0
        for crate in self.resolve(names):
            if crate.is_published():
                print(f"Skip {crate.name} {crate.version}: already on crates.io.")
                continue
            self.publish(crate)
            if not self.dry_run:
                self.wait_until_published(crate)
            published += 1

        if published:
            print(f"Done. Published {published} crate(s).")
        else:
            print("Nothing to do; all versions already published.")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Publish workspace crates to crates.io, skipping versions already there.",
    )
    parser.add_argument(
        "crates",
        nargs="*",
        default=DEFAULT_CRATES,
        metavar="CRATE",
        help=(
            "Crate names to publish in dependency order "
            f"(default: {', '.join(DEFAULT_CRATES)})."
        ),
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Pass --dry-run to cargo publish.",
    )
    parser.add_argument(
        "--no-verify",
        action="store_true",
        help="Pass --no-verify to cargo publish (when the same commit was already built).",
    )

    return parser.parse_args()


def main() -> int:
    args = parse_args()

    try:
        Publisher(root=REPO_ROOT, dry_run=args.dry_run, no_verify=args.no_verify).run(args.crates)
    except RuntimeError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as error:
        return error.returncode

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
