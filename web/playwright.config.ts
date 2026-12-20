import { defineConfig } from '@playwright/test'

const address = '127.0.0.1:18787'
const baseURL = `http://${address}`
const visualAddress = '127.0.0.1:18789'
const visualURL = `http://${visualAddress}`

export default defineConfig({
  testDir: './tests',
  // All sessions share one simulated keyboard and mouse.
  workers: 1,
  use: { baseURL, channel: process.env.PLAYWRIGHT_CHANNEL },
  projects: [
    { name: 'simulator', testMatch: 'console.spec.ts' },
    { name: 'visual', testMatch: 'visual.spec.ts', use: { baseURL: visualURL } },
    { name: 'authentication', testMatch: ['auth.spec.ts', 'admin.spec.ts'], use: { baseURL: 'http://127.0.0.1:18788' } },
  ],
  webServer: [{
    command: 'cargo run --locked -p kvm-server',
    cwd: '..',
    env: { OHMYKVM_LISTEN: address, OHMYKVM_DEV_MODE: '1', OHMYKVM_SESSION_KEY: 'playwright-development-key-0123456789' },
    url: `${baseURL}/healthz`,
    timeout: 120_000,
  }, {
    command: 'node tests/auth-server.mjs',
    gracefulShutdown: { signal: 'SIGTERM', timeout: 7000 },
    url: 'http://127.0.0.1:18788/healthz',
    timeout: 120_000,
  }, {
    // Keep visual sessions within their own service-wide login rate bucket.
    command: 'cargo run --locked -p kvm-server',
    cwd: '..',
    env: { OHMYKVM_LISTEN: visualAddress, OHMYKVM_DEV_MODE: '1', OHMYKVM_SESSION_KEY: 'playwright-visual-key-0123456789012345' },
    url: `${visualURL}/healthz`,
    timeout: 120_000,
  }],
})
