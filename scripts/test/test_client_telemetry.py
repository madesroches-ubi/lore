# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""The `[telemetry]` table of the user-level `config.toml`: a command exports to an OTLP/HTTP
collector, and a table that doesn't parse turns telemetry off without stopping the command."""

import os
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest

from lore import Lore


class Collector:
    """An OTLP/HTTP receiver that records the bodies posted to each path."""

    def __init__(self):
        self.bodies: dict[str, list[bytes]] = {}
        self._lock = threading.Lock()
        collector = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                with collector._lock:
                    collector.bodies.setdefault(self.path, []).append(body)
                self.send_response(200)
                self.send_header("Content-Type", "application/x-protobuf")
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *args):
                pass

        self._server = HTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._server.shutdown()
        self._server.server_close()

    def received(self, path: str) -> list[bytes]:
        with self._lock:
            return [body for body in self.bodies.get(path, []) if body]


def write_user_config(global_dir_name: str, text: str) -> None:
    config_dir = Path(global_dir_name) / "config"
    config_dir.mkdir(parents=True, exist_ok=True)
    (config_dir / "config.toml").write_text(text, encoding="utf-8")


def telemetry_table(port: int) -> str:
    return (
        "[telemetry.exporter]\n"
        f'endpoint = "http://127.0.0.1:{port}"\n'
        'protocol = "http/protobuf"\n'
        "queue_size = 512\n"
        "timeout = 5000\n"
        "[telemetry.metrics]\n"
        "export_interval_millis = 200\n"
    )


@pytest.mark.smoke
def test_commands_export_traces_and_metrics(new_lore_repo, global_dir_name):
    """Staging, committing and pushing with `[telemetry]` configured reaches the collector with
    traces and metrics, flushed by the processes' shutdown."""
    with Collector() as collector:
        write_user_config(global_dir_name, telemetry_table(collector.port))
        repo: Lore = new_lore_repo()
        with repo.open_file("telemetry.bin", "w+b") as output_file:
            output_file.write(os.urandom(100_000))
        repo.stage(scan=True)
        repo.commit("Telemetry", offline=True)
        repo.push()

        assert collector.received("/v1/traces")
        assert collector.received("/v1/metrics")


@pytest.mark.smoke
def test_a_telemetry_table_that_does_not_parse_leaves_the_command_running(
    lore_executable_path, lore_subprocess_env, global_dir_name
):
    """A bad `[telemetry]` table warns on standard error and exits 0, where a bad `[auth]` table
    stops the command."""
    write_user_config(global_dir_name, "[telemetry]\nbogus = 1\n")
    env = dict(lore_subprocess_env)
    env.pop("LORE_AUTH_STORE", None)
    env.pop("LORE_AUTH_PATH", None)

    result = subprocess.run(
        [lore_executable_path, "auth", "list"],
        env=env,
        capture_output=True,
        text=True,
    )

    assert result.returncode == 0, result.stderr
    assert "warning: telemetry is off" in result.stderr
