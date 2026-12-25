#!/usr/bin/env bash
# Exercise real HTTPS with a disposable, locally trusted test certificate.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"
stage=$(mktemp -d "${TMPDIR:-/tmp}/ohmykvm-tls.XXXXXX")
trap 'rm -rf "$stage"' EXIT
umask 077
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=localhost' \
    -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1' \
    -keyout "$stage/key.pem" -out "$stage/cert.pem" >"$stage/openssl.log" 2>&1
cargo build --quiet --locked -p kvm-server --message-format=json >"$stage/build.jsonl"
python3 - "$stage" <<'PY'
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import sys
import time

stage = Path(sys.argv[1])
binary = next(item['executable'] for item in map(json.loads, (stage / 'build.jsonl').read_text().splitlines())
              if item.get('executable') and item.get('target', {}).get('name') == 'kvm-server')
environment = {key: value for key, value in os.environ.items() if not key.startswith('OHMYKVM_')}
environment.update(OHMYKVM_DEV_MODE='0', OHMYKVM_SESSION_KEY=secrets.token_hex(32),
                   OHMYKVM_DATABASE=str(stage / 'state.sqlite3'))
process = None
log = (stage / 'server.log').open('w+')

def start(tls):
    global process, port, origin
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        port = listener.getsockname()[1]
    origin = f'{"https" if tls else "http"}://localhost:{port}'
    env = dict(environment, OHMYKVM_LISTEN=f'127.0.0.1:{port}')
    if tls:
        env.update(OHMYKVM_TLS_CERT=str(stage / 'cert.pem'), OHMYKVM_TLS_KEY=str(stage / 'key.pem'),
                   OHMYKVM_PUBLIC_ORIGIN=origin)
    process = subprocess.Popen([binary], env=env, stdout=log, stderr=log)
    for _ in range(100):
        if process.poll() is not None:
            raise RuntimeError('server exited before becoming ready')
        try:
            if call('GET', '/healthz', tls=tls)[0] == 200:
                return
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(0.1)
    raise RuntimeError('server did not become ready')

def stop():
    global process
    if process is not None:
        process.terminate()
        try:
            process.wait(timeout=7)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise RuntimeError('server did not honor SIGTERM')
        process = None

def call(method, path, body=None, tls=False, cookie=None, csrf=None):
    connection = (http.client.HTTPSConnection('localhost', port, timeout=3,
                   context=ssl.create_default_context(cafile=str(stage / 'cert.pem')))
                  if tls else http.client.HTTPConnection('localhost', port, timeout=3))
    headers = {'Origin': origin, 'Content-Type': 'application/json'}
    if cookie:
        headers['Cookie'] = cookie
    if csrf:
        headers['X-CSRF-Token'] = csrf
    try:
        connection.request(method, path, body, headers)
        response = connection.getresponse()
        return response.status, response.getheaders(), response.read()
    finally:
        connection.close()

try:
    start(False)
    status, headers, _ = call('GET', '/api/v1/status')
    assert status == 200
    cookies = [value for name, value in headers if name.lower() == 'set-cookie']
    assert len(cookies) == 2 and all('; Secure' not in value for value in cookies)
    stop()
    start(True)
    status, headers, body = call('GET', '/api/v1/status', tls=True)
    assert status == 200 and json.loads(body)['mode'] == 'simulator'
    cookies = [value for name, value in headers if name.lower() == 'set-cookie']
    assert len(cookies) == 2 and all('; Secure' in value and 'SameSite=Strict' in value for value in cookies)
    session = next(value for value in cookies if value.startswith('ohmykvm_session='))
    csrf = next(value for value in cookies if value.startswith('ohmykvm_csrf='))
    assert '; HttpOnly' in session and '; HttpOnly' not in csrf
    cookie = '; '.join(value.split(';')[0] for value in cookies)
    status, headers, body = call('GET', '/api/v1/me', tls=True, cookie=cookie)
    assert status == 200 and json.loads(body)['role'] == 'admin'
    assert not any(name.lower() == 'set-cookie' for name, _ in headers)
    # A well-formed but absent connection exercises CSRF without granting control.
    payload = json.dumps({'connection_id': '00000000-0000-0000-0000-000000000000'})
    status, _, body = call('POST', '/api/v1/control/lease', payload, tls=True, cookie=cookie)
    assert status == 403 and json.loads(body)['error'] == 'csrf_invalid'
    status, _, body = call('POST', '/api/v1/control/lease', payload, tls=True, cookie=cookie,
                           csrf=csrf.split(';')[0].split('=', 1)[1])
    assert status == 404 and json.loads(body)['error'] == 'connection_not_found'
    print('TLS integration passed with certificate verification, secure cookies and SIGTERM shutdown')
finally:
    try:
        stop()
    finally:
        log.seek(0)
        if sys.exc_info()[0] is not None:
            sys.stderr.write(log.read())
        log.close()
PY
