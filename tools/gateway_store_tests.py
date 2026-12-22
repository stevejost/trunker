#!/usr/bin/env python3
"""Run the gateway's profile tests against a throwaway PostgreSQL.

Usage:
    tools/gateway_store_tests.py [CARGO TEST ARGS...]

Starts a postgres:18-alpine container with a unique name, a password made
for this run, a free port on 127.0.0.1 and an anonymous volume, with TLS
from a certificate also made for this run. Then runs, with
TRUNKER_TEST_DATABASE_URL, TRUNKER_TEST_DATABASE_CONTAINER and
SSL_CERT_FILE set, the ignored tests of
- crates/gateway/src/store.rs: the store alone;
- crates/gateway/tests/gateway/profiles.rs: the gateway end to end, one
  test at a time, as some stop and start the container.
At the end it removes the container and its volume, whatever happened.
Extra arguments go to `cargo test`.

Needs Docker, openssl and cargo. Standard library only.
"""

import os
import pathlib
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import time

IMAGE = "postgres:18-alpine"
READY_TIMEOUT_S = 60
REPOSITORY = pathlib.Path(__file__).resolve().parent.parent

# A server certificate for localhost, which rustls accepts as its own
# trust anchor: not a CA, and with a subject alternative name.
CERTIFICATE_CONFIG = """\
[req]
distinguished_name = name
x509_extensions = extensions
prompt = no
[name]
CN = localhost
[extensions]
basicConstraints = critical, CA:FALSE
subjectAltName = DNS:localhost
"""

# Run as the server's user; standard input is the key and certificate.
ENABLE_TLS = """\
set -e
umask 077
cat > "$PGDATA/server.pem"
psql -q -U postgres \
  -c "ALTER SYSTEM SET ssl_cert_file = 'server.pem'" \
  -c "ALTER SYSTEM SET ssl_key_file = 'server.pem'" \
  -c "ALTER SYSTEM SET ssl = on" \
  -c "SELECT pg_reload_conf()" > /dev/null
"""


def run(*command, **options):
    """Run a command that must succeed and return its output."""
    return subprocess.run(
        command, check=True, stdout=subprocess.PIPE, text=True, **options
    ).stdout.strip()


def make_certificate(directory):
    """Write a key and certificate; return their paths."""
    config = directory / "openssl.cnf"
    key, certificate = directory / "key.pem", directory / "certificate.pem"
    config.write_text(CERTIFICATE_CONFIG)
    run("openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
        "-nodes", "-days", "1", "-config", config, "-keyout", key, "-out", certificate,
        stderr=subprocess.DEVNULL)
    return key, certificate


def free_port():
    """A port free now. Docker's own choice would change when the tests
    restart the container."""
    with socket.create_server(("127.0.0.1", 0)) as listener:
        return listener.getsockname()[1]


def start_server(name, password, port):
    """Start the container and wait until it accepts TCP connections."""
    run("docker", "run", "--detach", "--name", name, "--pull", "never",
        "--publish", f"127.0.0.1:{port}:5432",
        "--env", "POSTGRES_PASSWORD", IMAGE,
        env={**os.environ, "POSTGRES_PASSWORD": password})
    deadline = time.monotonic() + READY_TIMEOUT_S
    # The image's set-up phase listens on the Unix socket only, so TCP
    # means the real server.
    ready = ["docker", "exec", name, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"]
    while subprocess.run(ready, stderr=subprocess.DEVNULL).returncode != 0:
        if time.monotonic() > deadline:
            raise TimeoutError(f"PostgreSQL was not ready within {READY_TIMEOUT_S} s")
        time.sleep(0.2)


def main():
    # Turn a termination into an exception, so that `finally` runs.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    name = f"trunker-store-test-{secrets.token_hex(8)}"
    password = secrets.token_hex(24)
    tests = ["cargo", "test", "-p", "trunker-gateway", *sys.argv[1:]]
    suites = [
        ["--lib", "store::", "--", "--ignored"],
        ["--test", "gateway", "profiles::", "--", "--ignored", "--test-threads=1"],
    ]
    # Built before SSL_CERT_FILE is set, which would break cargo's downloads.
    subprocess.run([*tests, "--lib", "--test", "gateway", "--no-run"], cwd=REPOSITORY, check=True)
    try:
        with tempfile.TemporaryDirectory() as directory:
            key, certificate = make_certificate(pathlib.Path(directory))
            port = free_port()
            start_server(name, password, port)
            run("docker", "exec", "-i", "-u", "postgres", name, "sh", "-c", ENABLE_TLS,
                input=key.read_text() + certificate.read_text())
            url = f"postgres://postgres:{password}@localhost:{port}/postgres?sslmode=require"
            environment = {**os.environ, "TRUNKER_TEST_DATABASE_URL": url,
                           "TRUNKER_TEST_DATABASE_CONTAINER": name,
                           "SSL_CERT_FILE": str(certificate)}
            # Every suite runs, even after a failure.
            return max([
                subprocess.run([*tests, *suite], cwd=REPOSITORY, env=environment).returncode
                for suite in suites
            ])
    finally:
        # Only ever this run's own container, paused, stopped or running;
        # absent if it never started.
        subprocess.run(["docker", "rm", "--force", "--volumes", name],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


if __name__ == "__main__":
    sys.exit(main())
