import { defineConfig } from '@playwright/test'

const address = '127.0.0.1:18787'
const baseURL = `http://${address}`
const visualAddress = '127.0.0.1:18789'
const visualURL = `http://${visualAddress}`
const streamAddress = '127.0.0.1:18790'

// Each suite has an independent login rate limit and simulated keyboard.
function simulator(listen: string) {
  return {
    command: 'cargo run --locked -p kvm-server',
    cwd: '..',
    env: { OHMYKVM_LISTEN: listen, OHMYKVM_DEV_MODE: '1', OHMYKVM_SESSION_KEY: `playwright-development-key-${listen}` },
    url: `http://${listen}/healthz`,
    timeout: 120_000,
  }
}

export default defineConfig({
  testDir: './tests',
  // All sessions share one simulated keyboard and mouse.
  workers: 1,
  use: { baseURL, channel: process.env.PLAYWRIGHT_CHANNEL },
  projects: [
    { name: 'simulator', testMatch: 'console.spec.ts' },
    { name: 'stream', testMatch: 'stream.spec.ts', use: { baseURL: `http://${streamAddress}` } },
    { name: 'visual', testMatch: 'visual.spec.ts', use: { baseURL: visualURL } },
    { name: 'authentication', testMatch: ['auth.spec.ts', 'admin.spec.ts'], use: { baseURL: 'http://127.0.0.1:18788' } },
  ],
  webServer: [simulator(address), simulator(visualAddress), simulator(streamAddress), {
    command: 'node tests/auth-server.mjs',
    gracefulShutdown: { signal: 'SIGTERM', timeout: 7000 },
    url: 'http://127.0.0.1:18788/healthz',
    timeout: 120_000,
  }],
})
