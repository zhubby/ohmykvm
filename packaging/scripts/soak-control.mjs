// Hardware-free control/recovery probes for the long-running simulator soak.
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { setTimeout as delay } from 'node:timers/promises'
import { createConnection } from 'node:net'
const require = createRequire(new URL('../../web/package.json', import.meta.url))
const WebSocket = require('ws')
const [address, cookieFile, secondsText = '30'] = process.argv.slice(2)
const until = Date.now() + Number(secondsText) * 1000
const hardStop = setTimeout(() => { console.error('control soak exceeded its bounded runtime'); process.exit(1) }, Number(secondsText) * 1000 + 60000)
hardStop.unref()
const base = `http://${address}`
let cycles = 0

function session() {
  const entries = readFileSync(cookieFile, 'utf8').split('\n')
    .filter(line => line && (!line.startsWith('#') || line.startsWith('#HttpOnly_')))
    .map(line => line.split('\t')).filter(fields => fields.length >= 7)
  return {
    cookie: entries.map(fields => `${fields[5]}=${fields[6]}`).join('; '),
    csrf: entries.find(fields => fields[5] === 'ohmykvm_csrf')?.[6],
  }
}
async function api(path, method = 'GET', body) {
  const { cookie, csrf } = session()
  const result = await fetch(`${base}${path}`, { method,
    headers: { Cookie: cookie, Origin: base, 'X-CSRF-Token': csrf, 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(5000) })
  if (!result.ok) throw new Error(`${method} ${path} returned ${result.status}`)
  return result.status === 204 ? null : result.json()
}
function controlSocket() {
  const socket = new WebSocket(`ws://${address}/api/v1/control/ws`, { origin: base, headers: { Cookie: session().cookie } })
  const messages = []
  let failure
  socket.on('message', bytes => messages.push(JSON.parse(bytes.toString())))
  socket.on('error', error => { failure = error })
  async function receive(kind) {
    const deadline = Date.now() + 5000
    while (Date.now() < deadline) {
      if (failure) throw failure
      const index = messages.findIndex(message => message.type === kind)
      if (index >= 0) return messages.splice(index, 1)[0]
      await delay(10)
    }
    throw new Error(`timed out waiting for ${kind}`)
  }
  return { socket, receive }
}
async function slowViewer() {
  const split = address.lastIndexOf(':')
  const socket = createConnection({ host: address.slice(0, split), port: Number(address.slice(split + 1)) })
  socket.on('error', () => {})
  try {
    await new Promise((resolve, reject) => { socket.once('connect', resolve); socket.once('error', reject) })
    socket.write(`GET /video/stream.mjpeg HTTP/1.1\r\nHost: ${address}\r\nCookie: ${session().cookie}\r\n\r\n`)
    // Never consume the incoming data. TCP and HTTP backpressure must evict it.
    socket.pause()
    let observed = false
    const began = Date.now()
    while (Date.now() - began < 45000) {
      const status = await api('/api/v1/status')
      observed ||= status.video.viewers >= 2
      if (observed && status.video.viewers === 1) {
        console.log(`slow viewer probe utc=${new Date().toISOString()} eviction_ms=${Date.now() - began} frame=${status.video.seq}`)
        return
      }
      await delay(250)
    }
    throw new Error('slow viewer was not evicted within 45 seconds')
  } finally { socket.destroy() }
}

async function probe() {
  let socket
  try {
    const control = controlSocket()
    socket = control.socket
    const { connection_id } = await control.receive('ready')
    const { lease_id } = await api('/api/v1/control/lease', 'POST', { connection_id })
    let seq = 0
    const input = async (type, payload) => {
      socket.send(JSON.stringify({ version: 1, type, lease_id, seq: ++seq,
        request_id: `soak-${cycles}-${seq}`, sent_at: Date.now(), payload }))
      await control.receive('input_ack')
    }
    await input('key_down', { usage: 4 })
    await input('mouse_button', { button: 0, down: true })
    const pressed = await api('/api/v1/status')
    if (pressed.hid.keys_down !== 1 || pressed.hid.buttons_down !== 1) throw new Error('input was not applied')
    const reason = cycles % 2 ? 'disconnect' : 'heartbeat_timeout'
    const began = Date.now()
    if (reason === 'disconnect') socket.terminate()
    else await control.receive('lease_expired')
    let released
    do {
      released = await api('/api/v1/status')
      if (!released.lease.active && released.hid.keys_down === 0 && released.hid.buttons_down === 0) break
      await delay(20)
    } while (Date.now() - began < 3000)
    if (released.lease.active || released.hid.keys_down || released.hid.buttons_down) throw new Error('release exceeded 3 seconds')
    console.log(`control probe utc=${new Date().toISOString()} cycle=${++cycles} reason=${reason} release_ms=${Date.now() - began}`)
  } finally {
    socket?.terminate()
  }
}
try {
  do {
    await probe()
    if (cycles % 10 === 1) await slowViewer()
    if (Date.now() < until) await delay(Math.min(30000, until - Date.now()))
  } while (Date.now() < until)
  console.log(`control soak passed cycles=${cycles}`)
} catch (error) {
  console.error(error)
  process.exitCode = 1
}
