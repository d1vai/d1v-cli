#!/usr/bin/env python3
from __future__ import annotations

import importlib.util
import sys
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest.mock import patch


MODULE_PATH = Path(__file__).with_name("publish.py")
SPEC = importlib.util.spec_from_file_location("d1v_publish", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
publish = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = publish
SPEC.loader.exec_module(publish)


class PublisherTests(unittest.TestCase):
    def setUp(self) -> None:
        self.publisher = publish.Publisher(Path.cwd(), dry_run=False)
        self.crate = publish.Crate("d1v-api", "0.1.8")

    def test_wait_until_published_retries_until_downloadable(self) -> None:
        with (
            patch.object(publish.Crate, "is_published", side_effect=[False, True]),
            patch.object(publish.time, "sleep") as sleep,
        ):
            self.publisher.wait_until_published(
                self.crate, timeout_seconds=1, poll_seconds=0.01
            )

        sleep.assert_called_once_with(0.01)

    def test_wait_until_published_times_out(self) -> None:
        with patch.object(publish.Crate, "is_published", return_value=False):
            with self.assertRaisesRegex(RuntimeError, "timed out waiting"):
                self.publisher.wait_until_published(
                    self.crate, timeout_seconds=0, poll_seconds=0
                )

    RATE_LIMITED = (
        "error: failed to publish d1v-daemon v0.1.50 to registry at https://crates.io\n\n"
        "Caused by:\n  the remote server responded with an error (status 429 Too Many "
        "Requests): You have published too many new crates in a short period of time. "
        "Please try again after Fri, 11 Dec 2026 08:17:36 GMT and see "
        "https://crates.io/docs/rate-limits for more details.\n"
    )

    def test_rate_limit_retry_at_reads_the_time(self) -> None:
        retry_at = publish.rate_limit_retry_at(self.RATE_LIMITED)
        self.assertEqual(
            retry_at, datetime(2026, 12, 11, 8, 17, 36, tzinfo=timezone.utc)
        )
        self.assertIsNone(publish.rate_limit_retry_at("error: some other failure"))

    def test_publish_waits_out_the_rate_limit_and_retries(self) -> None:
        now = datetime(2026, 12, 11, 8, 10, 0, tzinfo=timezone.utc)
        with (
            patch.object(
                publish.Publisher,
                "run_command",
                side_effect=[(101, self.RATE_LIMITED), (0, "")],
            ) as run,
            patch.object(publish.Crate, "is_published", return_value=False),
            patch.object(publish, "utc_now", return_value=now),
            patch.object(publish.time, "sleep") as sleep,
        ):
            self.publisher.publish(self.crate)

        self.assertEqual(run.call_count, 2)
        sleep.assert_called_once_with(456 + publish.RATE_LIMIT_MARGIN_SECONDS)

    def test_publish_fails_at_once_on_other_errors(self) -> None:
        with (
            patch.object(
                publish.Publisher, "run_command", return_value=(101, "error: bad manifest")
            ),
            patch.object(publish.time, "sleep") as sleep,
        ):
            with self.assertRaises(publish.subprocess.CalledProcessError):
                self.publisher.publish(self.crate)

        sleep.assert_not_called()

    def test_publish_stops_when_the_upload_went_through(self) -> None:
        with (
            patch.object(
                publish.Publisher, "run_command", return_value=(101, self.RATE_LIMITED)
            ) as run,
            patch.object(publish.Crate, "is_published", return_value=True),
            patch.object(publish.time, "sleep") as sleep,
        ):
            self.publisher.publish(self.crate)

        run.assert_called_once()
        sleep.assert_not_called()


if __name__ == "__main__":
    unittest.main()
