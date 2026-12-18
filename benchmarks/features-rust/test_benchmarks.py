import io
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

import http_bench
import redis_bench


class SessionTests(unittest.TestCase):
    def test_server_leads_its_own_group_without_setsid_utility(self):
        launcher = Path(__file__).with_name("start_session.py")
        with subprocess.Popen(
            [sys.executable, launcher, sys.executable, "-c",
             "import os; print(os.getpid(), os.getpgrp(), os.getsid(0))"],
            env={"PATH": ""}, stdout=subprocess.PIPE, text=True,
        ) as server:
            output, _ = server.communicate(timeout=5)
            self.assertEqual(server.returncode, 0)
            self.assertEqual(output.split(), [str(server.pid)] * 3)


def report():
    return {
        "summary": {"total": 5, "requestsPerSec": 20, "successRate": 1},
        "latencyPercentiles": {"p50": 0.001, "p99": 0.01},
        "statusCodeDistribution": {"200": 100},
        "errorDistribution": {},
    }


class HttpTests(unittest.TestCase):
    def test_only_complete_successes_count(self):
        self.assertIn("[200] 100", http_bench.validate(report(), 5))
        for bad in [
            {"statusCodeDistribution": {"200": 5, "500": 95}},
            {"statusCodeDistribution": {"200": 5}},
            {"statusCodeDistribution": {}},
            {"errorDistribution": {"timeout": 1}},
            {"summary": {"total": 1, "requestsPerSec": 100, "successRate": 1}},
            {"summary": {"total": 5, "requestsPerSec": 20, "successRate": False}},
            {"summary": {"total": 5, "requestsPerSec": 20, "successRate": True}},
            {"summary": {"total": 5, "requestsPerSec": 2000, "successRate": 1},
             "statusCodeDistribution": {"200": 9999}},
        ]:
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                http_bench.validate({**report(), **bad}, 5)

    @patch("http_bench.subprocess.run", return_value=Mock(returncode=1))
    @patch("http_bench.time.monotonic", side_effect=[0, 21])
    def test_unready_route_fails(self, clock, curl):
        with self.assertRaisesRegex(RuntimeError, "not ready"):
            http_bench.bench("url", "1s", "5s", "64")

    @patch("http_bench.subprocess.run", return_value=Mock(returncode=0, stdout=b"200"))
    @patch("http_bench.subprocess.check_output")
    def test_warmup_and_measurement_are_both_checked(self, oha, curl):
        oha.return_value = b"not JSON"
        with self.assertRaises(ValueError):
            http_bench.bench("url", "5s", "5s", "64")
        oha.side_effect = [json.dumps(report()), subprocess.CalledProcessError(1, "oha")]
        with self.assertRaises(subprocess.CalledProcessError):
            http_bench.bench("url", "5s", "5s", "64")


class RedisTests(unittest.TestCase):
    subscribed = b"*2\r\n$13\r\nbench:trigger\r\n:1\r\n"
    reset = b"+OK\r\n"

    def test_publisher_requires_one_subscriber_for_every_message(self):
        for invalid in [b":0\r\n", b":2\r\n", b"", b":1\r"]:
            replies = self.subscribed + self.reset + b":1\r\n" * 99 + invalid
            with self.subTest(invalid=invalid), self.assertRaises(RuntimeError):
                redis_bench.run(Mock(), io.BytesIO(replies), "test")

    def test_warmup_must_complete_before_reset(self):
        replies = self.subscribed + self.reset + b":1\r\n" * 100 + b"$3\r\n101\r\n"
        sock = Mock()
        with self.assertRaisesRegex(RuntimeError, "warmup"):
            redis_bench.run(sock, io.BytesIO(replies), "test")
        self.assertEqual(sock.sendall.call_count, 4)

    def test_publishing_counts_toward_deadline(self):
        replies = self.subscribed + self.reset + b":1\r\n" * 100
        with patch("redis_bench.time.monotonic", side_effect=[0, 0, 1, 62]):
            with self.assertRaisesRegex(TimeoutError, "publishing"):
                redis_bench.run(Mock(), io.BytesIO(replies), "test")

    def test_timeout_and_overcount(self):
        for target in (1, 100, 100_000):
            with patch("redis_bench.time.monotonic", side_effect=[0, 61]):
                with self.assertRaises(TimeoutError):
                    redis_bench.wait_for(lambda: target - 1, target, 60, "test")
            with self.assertRaises(RuntimeError):
                redis_bench.wait_for(lambda: target + 1, target, 60, "test")
            redis_bench.wait_for(lambda: target, target, 60, "test")


if __name__ == "__main__":
    unittest.main()
