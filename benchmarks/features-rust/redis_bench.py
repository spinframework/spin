"""Bounded Redis trigger publisher, shared by the native and Spin runs."""

import signal
import socket
import sys
import time

CHANNEL = "bench:trigger"
KEY = "bench:redis_trigger_count"


def encode(*args):
    return (f"*{len(args)}\r\n" +
            "".join(f"${len(arg)}\r\n{arg}\r\n" for arg in args)).encode("ascii")


def reply(stream):
    line = stream.readline(1024)
    if not line.endswith(b"\r\n"):
        raise RuntimeError("incomplete Redis reply")
    kind, value = line[:1], line[1:-2]
    if kind == b":":
        return int(value)
    if kind == b"+":
        return value
    if kind == b"*":
        return [reply(stream) for _ in range(int(value))]
    if kind == b"$":
        size = int(value)
        if 0 <= size <= 1024:
            data = stream.read(size + 2)
            if len(data) == size + 2 and data.endswith(b"\r\n"):
                return data[:-2]
    raise RuntimeError(f"unexpected Redis reply: {line!r}")


def wait_for(read, target, timeout, label):
    deadline = time.monotonic() + timeout
    while True:
        count = read()
        if time.monotonic() >= deadline:
            raise TimeoutError(f"{label}: got {count}, expected {target}")
        if count == target:
            return
        if count > target:
            raise RuntimeError(f"{label}: got {count}, expected {target}")
        time.sleep(0.002)


def run(sock, stream, label):
    def command(*args):
        sock.sendall(encode(*args))
        return reply(stream)

    def subscribers():
        channel, count = command("PUBSUB", "NUMSUB", CHANNEL)
        if channel != CHANNEL.encode():
            raise RuntimeError(f"unexpected channel: {channel!r}")
        return count

    if label == "--check-empty":
        if subscribers() != 0:
            raise RuntimeError(f"{CHANNEL} already has a subscriber")
        return
    wait_for(subscribers, 1, 20, "subscription")

    def burst(n, phase):
        data = b"".join(encode("PUBLISH", CHANNEL, f"msg-{i}") for i in range(n))
        if command("SET", KEY, "0") != b"OK":
            raise RuntimeError("could not reset Redis counter")
        start = time.monotonic()
        sock.sendall(data)
        for i in range(n):
            received = reply(stream)
            if received != 1:
                raise RuntimeError(f"{phase} PUBLISH {i}: {received} subscribers, expected 1")
        remaining = 60 - (time.monotonic() - start)
        if remaining <= 0:
            raise TimeoutError(f"{phase}: publishing exceeded 60 seconds")
        wait_for(lambda: int(command("GET", KEY)), n, remaining, phase)
        return time.monotonic() - start

    burst(100, "warmup")
    n = 100_000
    elapsed = burst(n, "measurement")
    print(f"  {label}: {n} msgs in {elapsed:.4f}s => {n / elapsed:.1f} msg/s")


if __name__ == "__main__":
    # Also bound blocked I/O and a peer trickling partial replies.
    signal.alarm(150)
    with socket.create_connection(("127.0.0.1", 56379), timeout=5) as connection:
        with connection.makefile("rb") as reader:
            run(connection, reader, sys.argv[1])
