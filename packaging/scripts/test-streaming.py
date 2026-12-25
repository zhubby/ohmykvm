#!/usr/bin/env python3
"""Real TCP backpressure test with generated frames and an isolated server."""
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

root = Path(__file__).resolve().parents[2]
with tempfile.TemporaryDirectory(prefix="ohmykvm-streaming-") as directory:
    metadata = subprocess.check_output(["cargo", "build", "--quiet", "--locked", "-p", "kvm-server", "--message-format=json"], cwd=root, text=True)
    binary = next(item["executable"] for item in map(json.loads, metadata.splitlines())
                  if item.get("executable") and item.get("target", {}).get("name") == "kvm-server")
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    host = f"127.0.0.1:{port}"
    environment = {key: value for key, value in os.environ.items() if not key.startswith("OHMYKVM_")}
    environment.update(OHMYKVM_LISTEN=host, OHMYKVM_DEV_MODE="1", OHMYKVM_SESSION_KEY="streaming-test-key-0123456789")
    log = open(Path(directory) / "server.log", "w+")
    process = subprocess.Popen([binary], cwd=root, env=environment, stdout=log, stderr=log)
    slow = None
    fast = None
    def call(method, path, cookie=None):
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
        try:
            headers = {"Origin": f"http://{host}"}
            if cookie:
                headers["Cookie"] = cookie
            connection.request(method, path, headers=headers)
            response = connection.getresponse()
            body = response.read()
            assert response.status in (200, 204), (response.status, body)
            return response.getheaders(), body
        finally:
            connection.close()
    try:
        for _ in range(100):
            if process.poll() is not None:
                raise RuntimeError("server exited")
            try:
                call("GET", "/healthz")
                break
            except OSError:
                time.sleep(0.1)
        else:
            raise RuntimeError("server not ready")
        headers, _ = call("GET", "/api/v1/capabilities")
        cookie = "; ".join(value.split(";")[0] for name, value in headers if name.lower() == "set-cookie")
        slow = socket.socket()
        slow.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024)
        slow.settimeout(3)
        slow.connect(("127.0.0.1", port))
        slow.sendall(f"GET /video/stream.mjpeg HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n\r\n".encode())
        # Never read this socket. The healthy viewer must continue advancing.
        fast = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
        fast.request("GET", "/video/stream.mjpeg", headers={"Cookie": cookie})
        response = fast.getresponse()
        assert response.status == 200
        assert response.getheader("Cache-Control") == "no-store, no-transform"
        assert response.getheader("X-Frame-Wait") is None
        began = time.monotonic()
        first = last = None
        recovered = False
        saw_two = False
        frames = 0
        while time.monotonic() - began < 40:
            line = response.readline()
            assert line, "healthy stream closed"
            if not line.startswith(b"X-Frame-Seq: "):
                continue
            seq = int(line.split(b":", 1)[1])
            if first is None:
                first = seq
            if last is not None:
                assert seq > last, (last, seq)
            last = seq
            frames += 1
            if frames % 10 == 0:
                status = json.loads(call("GET", "/api/v1/status", cookie)[1])
                saw_two |= status["video"]["viewers"] == 2
                if saw_two and status["video"]["viewers"] == 1:
                    recovered = True
                    break
        assert recovered, "stalled viewer retained its slot after TCP backpressure"
        assert frames > 10 and last > first, (frames, first, last)
        print(f"TCP streaming passed stalled_viewer_removed=true healthy_frames={frames} last_frame={last} elapsed_seconds={time.monotonic()-began:.2f}")
    finally:
        if slow:
            slow.close()
        if fast:
            fast.close()
        process.terminate()
        try:
            process.wait(timeout=7)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise RuntimeError("server failed bounded SIGTERM shutdown")
        log.seek(0)
        if process.returncode != 0:
            print(log.read())
        log.close()
