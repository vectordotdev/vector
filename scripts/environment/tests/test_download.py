#!/usr/bin/env python3
"""Exercise setup downloads with real curl against a local HTTP server."""

import collections
import http.server
import pathlib
import subprocess
import tempfile
import threading
import unittest


HELPER = pathlib.Path(__file__).resolve().parents[1] / "download.sh"


class DownloadTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.output = pathlib.Path(self.temp.name) / "download with spaces"
        self.responses = collections.defaultdict(collections.deque)
        self.requests = []
        test = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                test.requests.append(self.path)
                status, body, headers = test.responses[self.path].popleft()
                self.send_response(status)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args):
                pass

        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever)
        self.thread.start()
        self.addCleanup(self.stop_server)
        self.url = f"http://127.0.0.1:{self.server.server_port}"

    def stop_server(self):
        self.server.shutdown()
        self.thread.join()
        self.server.server_close()

    def respond(self, path, status, body=b"", **headers):
        self.responses[path].append((status, body, headers))

    def download(self, *options):
        # Skip only the retry delay; HTTP responses and curl are real.
        return subprocess.run(
            [
                "/bin/bash", "-c",
                'set -euo pipefail; source "$1"; sleep() { :; }; '
                'shift; download_with_retry "$@"',
                "bash", str(HELPER), self.url + "/asset", str(self.output),
                "--max-time", "5", *options,
            ],
            capture_output=True, timeout=15,
        )

    def test_success_without_retry(self):
        self.respond("/asset", 200, b"archive")
        result = self.download("--proto", "=http")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests, ["/asset"])
        self.assertEqual(self.output.read_bytes(), b"archive")
        self.assertEqual(result.stdout, b"")

    def test_plain_curl_retry_does_not_handle_618(self):
        self.respond("/asset", 618, b"jwt:expired")
        result = subprocess.run(
            [
                "curl", "--fail", "--location", "--silent", "--show-error",
                "--retry", "1", "--max-time", "5", "--output", str(self.output),
                self.url + "/asset",
            ],
            capture_output=True, timeout=15,
        )
        self.assertEqual(result.returncode, 22)
        self.assertEqual(self.requests, ["/asset"])

    def test_expired_redirect_is_refetched(self):
        self.respond("/asset", 302, Location="/expired")
        self.respond("/expired", 618, b"jwt:expired")
        self.respond("/asset", 302, Location="/fresh")
        self.respond("/fresh", 200, b"archive")
        result = self.download()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests, ["/asset", "/expired", "/asset", "/fresh"])
        self.assertEqual(self.output.read_bytes(), b"archive")

    def test_transient_http_failure(self):
        self.respond("/asset", 503)
        self.respond("/asset", 200, b"archive")
        result = self.download()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests, ["/asset", "/asset"])
        self.assertEqual(self.output.read_bytes(), b"archive")

    def test_partial_download_is_overwritten(self):
        self.respond("/asset", 200, b"partial", **{"Content-Length": "100"})
        self.respond("/asset", 200, b"archive")
        result = self.download()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests, ["/asset", "/asset"])
        self.assertEqual(self.output.read_bytes(), b"archive")

    def test_last_attempt_can_succeed(self):
        for _ in range(5):
            self.respond("/asset", 618, b"jwt:expired")
        self.respond("/asset", 200, b"archive")
        result = self.download()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests, ["/asset"] * 6)
        self.assertEqual(self.output.read_bytes(), b"archive")

    def test_failures_are_bounded(self):
        for status in (618, 404):
            with self.subTest(status=status):
                self.requests.clear()
                for _ in range(6):
                    self.respond("/asset", status, b"error")
                result = self.download()
                self.assertEqual(result.returncode, 22)
                self.assertEqual(self.requests, ["/asset"] * 6)


if __name__ == "__main__":
    unittest.main()
