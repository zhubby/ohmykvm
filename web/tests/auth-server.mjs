// Each browser run gets a disposable database with no default credentials.
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const directory = mkdtempSync(join(tmpdir(), 'ohmykvm-auth-e2e-'))
const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..')
const server = spawn('cargo', ['run', '--locked', '-p', 'kvm-server'], {
  cwd: root,
  stdio: 'inherit',
  env: {
    ...process.env,
    OHMYKVM_LISTEN: '127.0.0.1:18788',
    OHMYKVM_DEV_MODE: '0',
    OHMYKVM_DATABASE: join(directory, 'auth.sqlite3'),
    OHMYKVM_SESSION_KEY: 'playwright-isolated-auth-session-key-0123456789',
  },
})
let stopping = false
const stop = () => {
  if (stopping) return
  stopping = true
  server.kill('SIGINT')
  setTimeout(() => server.kill('SIGKILL'), 5000).unref()
}
process.on('SIGINT', stop)
process.on('SIGTERM', stop)
server.on('error', error => {
  console.error(error)
  rmSync(directory, { recursive: true, force: true })
  process.exit(1)
})
server.on('exit', code => {
  rmSync(directory, { recursive: true, force: true })
  process.exit(stopping ? 0 : code ?? 1)
})
