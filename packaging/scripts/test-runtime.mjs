#!/usr/bin/env node
// Process-level crash, recovery and hardware-unavailable regression.
import assert from 'node:assert/strict'
import { spawn, execFileSync } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import net from 'node:net'
import { randomBytes } from 'node:crypto'
import { createRequire } from 'node:module'
const require = createRequire(new URL('../../web/package.json', import.meta.url))
const WebSocketClient = require('ws')
const root = process.cwd()
const build = execFileSync('cargo', ['build', '--quiet', '--locked', '-p', 'kvm-server', '--message-format=json'], { cwd: root, encoding: 'utf8' })
const binary = build.trim().split('\n').map(line => JSON.parse(line)).find(item => item.executable && item.target?.name === 'kvm-server').executable
const directory = mkdtempSync(join(tmpdir(), 'kvm-runtime-'))
const environment = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('OHMYKVM_')))
Object.assign(environment, { OHMYKVM_DATABASE: join(directory, 'state.sqlite3'), OHMYKVM_SESSION_KEY: randomBytes(32).toString('hex') })
const credentials = { username: 'runtime-test-admin', password: randomBytes(24).toString('hex') }
let child, origin, log = '', cookie = '', csrf = '', websocket
const delay = milliseconds => new Promise(resolve => setTimeout(resolve, milliseconds))
async function start(hardware = false) {
  const reservation = net.createServer()
  await new Promise(resolve => reservation.listen(0, '127.0.0.1', resolve))
  const port = reservation.address().port
  await new Promise(resolve => reservation.close(resolve))
  origin = 'http://127.0.0.1:' + port
  const env = { ...environment, OHMYKVM_LISTEN: '127.0.0.1:' + port, OHMYKVM_DEVICE_MODE: hardware ? 'hardware' : 'simulator' }
  if (hardware) env.OHMYKVM_CAPTURE_SOCKET = join(directory, 'absent.sock')
  child = spawn(binary, [], { cwd: root, env, stdio: ['ignore', 'pipe', 'pipe'] })
  child.stdout.on('data', data => { log += data })
  child.stderr.on('data', data => { log += data })
  for (let attempt = 0; attempt < 100; attempt++) {
    assert.equal(child.exitCode, null, 'server exited during startup')
    try { if ((await call('GET', '/healthz')).ok) return } catch {}
    await delay(50)
  }
  throw new Error('server readiness timeout')
}
async function stop(signal = 'SIGTERM') {
  if (!child || child.exitCode !== null || child.signalCode) return
  const ended = new Promise(resolve => child.once('exit', resolve))
  child.kill(signal)
  let timer
  try {
    await Promise.race([ended, new Promise((_, reject) => { timer = setTimeout(() => reject(new Error('shutdown timeout')), 7000) })])
  } finally { clearTimeout(timer) }
  if (signal === 'SIGTERM') assert.equal(child.exitCode, 0)
}
function call(method, path, body) {
  return fetch(origin + path, { method, headers: { Origin: origin, Cookie: cookie, 'X-CSRF-Token': csrf, 'Content-Type': 'application/json' }, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(3500) })
}
function receive(ws) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => { cleanup(); reject(new Error('WebSocket response timeout')) }, 3500)
    const message = data => { cleanup(); resolve(JSON.parse(String(data))) }
    const error = error => { cleanup(); reject(error) }
    function cleanup() { clearTimeout(timer); ws.off('message', message); ws.off('error', error) }
    ws.once('message', message)
    ws.once('error', error)
  })
}
async function connect() {
  websocket = new WebSocketClient(origin.replace('http:', 'ws:') + '/api/v1/control/ws', { headers: { Cookie: cookie, Origin: origin } })
  return receive(websocket)
}
async function input(lease, sequence, type, payload) {
  const response = receive(websocket)
  websocket.send(JSON.stringify({ version: 1, type, seq: sequence, lease_id: lease, request_id: 'runtime-test', sent_at: 0, payload }))
  return response
}
try {
  await start()
  const setup = await call('POST', '/api/v1/auth/setup', credentials)
  assert.equal(setup.status, 201)
  const login = await call('POST', '/api/v1/auth/login', credentials)
  assert.equal(login.status, 204)
  const cookies = login.headers.getSetCookie()
  cookie = cookies.map(value => value.split(';')[0]).join('; ')
  csrf = cookies.find(value => value.startsWith('ohmykvm_csrf=')).split(';')[0].split('=')[1]
  const ready = await connect()
  const acquired = await call('POST', '/api/v1/control/lease', { connection_id: ready.connection_id })
  assert.equal(acquired.status, 201)
  const lease = (await acquired.json()).lease_id
  assert.equal((await input(lease, 1, 'key_down', { usage: 4 })).type, 'input_ack')
  assert.equal((await (await call('GET', '/api/v1/status')).json()).hid.keys_down, 1)
  await stop('SIGKILL')
  websocket.close()
  await start()
  const recovered = await (await call('GET', '/api/v1/status')).json()
  assert.equal(recovered.hid.keys_down, 0)
  assert.equal(recovered.lease.active, false)
  await connect()
  assert.equal((await input(lease, 2, 'key_down', { usage: 5 })).error, 'no_lease')
  websocket.close()
  await stop()
  await start(true)
  const status = await (await call('GET', '/api/v1/status')).json()
  assert.equal(status.mode, 'hardware')
  assert.equal(status.video.source, 'capture-agent')
  assert.equal(status.video.state, 'offline')
  assert.equal(status.video.seq, 0)
  assert.equal((await call('GET', '/video/stream.mjpeg')).status, 503)
  const capabilities = await (await call('GET', '/api/v1/capabilities')).json()
  assert.equal(capabilities.video.value, null)
  assert.equal(capabilities.hid.value, null)
  const hardwareReady = await connect()
  assert.equal((await call('POST', '/api/v1/control/lease', { connection_id: hardwareReady.connection_id })).status, 503)
  assert(!log.includes(credentials.password))
  assert(!log.includes(csrf))
  assert(!log.includes(cookie))
  console.log('Runtime recovery passed crash_neutral=true durable_session=true stale_lease_rejected=true hardware_unavailable_readonly=true logs_redacted=true')
} finally {
  websocket?.close()
  await stop()
  if (child && child.exitCode === null && !child.signalCode) child.kill('SIGKILL')
  rmSync(directory, { recursive: true, force: true })
}
