"""Shared readiness, warmup and measurement checks for run.sh and probe.sh."""

import json
import math
import re
import subprocess
import sys
import time


def seconds(duration):
    match = re.fullmatch(r"(\d+(?:\.\d+)?)(ms|s|m|h)", duration)
    if not match:
        raise ValueError(f"expected duration in ms, s, m or h, got {duration!r}")
    value = float(match[1]) * {"ms": 0.001, "s": 1, "m": 60, "h": 3600}[match[2]]
    if not math.isfinite(value) or value <= 0:
        raise ValueError("expected a positive finite duration")
    return value


def validate(report, duration):
    codes = report["statusCodeDistribution"]
    errors = report["errorDistribution"]
    summary = report["summary"]
    if (set(codes) != {"200"} or type(codes["200"]) is not int or codes["200"] <= 0
            or errors != {} or summary["successRate"] != 1):
        raise ValueError(f"invalid HTTP run: statuses={codes}, errors={errors}")
    total = summary["total"]
    rate = summary["requestsPerSec"]
    latency = report["latencyPercentiles"]
    p50, p99 = latency["p50"], latency["p99"]
    if (not all(type(x) in (int, float) and math.isfinite(x)
                for x in (total, rate, p50, p99, summary["successRate"]))
            or total < duration * 0.99 or rate <= 0 or not 0 <= p50 <= p99
            or not math.isclose(rate * total, codes["200"], rel_tol=0, abs_tol=0.5)):
        raise ValueError(f"incomplete HTTP run: {summary}")
    return (f"Requests/sec: {rate:.2f}  50.00%: {1000*p50:.3f} ms  "
            f"99.00%: {1000*p99:.3f} ms  [200] {codes['200']}")


def measure(url, duration, concurrency):
    expected = seconds(duration)
    # Drain in-flight requests instead of allowing deadline errors in the report.
    output = subprocess.check_output([
        "oha", "-z", duration, "-w", "-t", "10s", "-c", concurrency,
        "--no-tui", "--output-format", "json", url,
    ], timeout=expected + 20)
    return validate(json.loads(output), expected)


def bench(url, warmup, duration, concurrency):
    deadline = time.monotonic() + 20
    while True:
        probe = subprocess.run([
            "curl", "-s", "--max-time", "2", "-o", "/dev/null",
            "-w", "%{http_code}", url,
        ], stdout=subprocess.PIPE)
        if probe.returncode == 0 and probe.stdout == b"200":
            break
        if time.monotonic() >= deadline:
            raise RuntimeError(f"{url} not ready")
        time.sleep(0.2)
    if warmup not in ("0", "0s"):
        measure(url, warmup, concurrency)
    print(measure(url, duration, concurrency))


if __name__ == "__main__":
    bench(*sys.argv[1:])
