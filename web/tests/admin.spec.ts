import { expect, test, type Page } from '@playwright/test'

const configuration = () => ({
  schema_version: 1, revision: 1, session_lifetime_seconds: 28800,
  video_write_timeout_seconds: 5, audit_retention_events: 10000,
  video_mode: { pixel_format: 'MJPG', width: 1280, height: 720, fps: 10 },
  max_video_viewers: 8, max_control_connections: 16,
})

async function mockConsole(page: Page, hardwareFps?: number) {
  const control = { grants: 0, releases: 0, polls: 0, messages: [] as string[] }
  await page.context().addCookies([{ name: 'ohmykvm_csrf', value: 'anonymous-test-csrf', domain: '127.0.0.1', path: '/' }])
  await page.route('**/api/v1/status', route => {
    control.polls++
    return route.fulfill({ json: {
      mode: hardwareFps ? 'hardware' : 'simulator',
      video: { seq: 1, width: 1280, height: 720, fps: hardwareFps ?? 10, viewers: 1 },
      hid: { keys_down: 0, buttons_down: 0, reports: 0 },
      lease: { active: control.grants > control.releases, ttl_ms: 2500 },
    } })
  })
  await page.addInitScript(() => {
    const original = window.fetch
    window.fetch = async (input, init) => {
      if (input !== '/video/stream.mjpeg') return original(input, init)
      const canvas = document.createElement('canvas')
      canvas.width = 8
      canvas.height = 8
      const jpeg = atob(canvas.toDataURL('image/jpeg').split(',')[1])
      return new Response(new ReadableStream({
        start(controller) {
          let seq = 0
          const frame = () => {
            const part = `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${jpeg.length}\r\nX-Frame-Seq: ${++seq}\r\n\r\n${jpeg}\r\n`
            controller.enqueue(Uint8Array.from(part, c => c.charCodeAt(0)))
          }
          frame()
          const timer = setInterval(frame, 500)
          init?.signal?.addEventListener('abort', () => { clearInterval(timer); controller.close() })
        },
      }), { headers: { 'Content-Type': 'multipart/x-mixed-replace; boundary=frame' } })
    }
  })
  await page.routeWebSocket('**/api/v1/control/ws', socket => {
    socket.send(JSON.stringify({ type: 'ready', connection_id: 'anonymous-connection' }))
    socket.onMessage(message => control.messages.push(String(message)))
  })
  await page.route('**/api/v1/control/lease', route => {
    if (route.request().method() === 'POST') {
      control.grants++
      return route.fulfill({ json: { lease_id: 'anonymous-lease' } })
    }
    control.releases++
    return route.fulfill({ status: 204 })
  })
  await page.route('**/api/v1/configuration', route => route.fulfill({ json: {
    configuration: configuration(), active_revision: 1, restart_required: false,
  } }))
  return control
}

async function openSettings(page: Page) {
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByRole('button', { name: '设备设置', exact: true })).toBeVisible()
  await page.getByRole('button', { name: '设备设置', exact: true }).click()
  await expect(page.getByRole('heading', { name: '设备设置', exact: true })).toBeVisible()
  await expect(page.getByLabel('会话有效期（秒）')).toHaveValue('28800')
}

test('匿名访问直接进入控制台，设备设置会暂停输入并可返回', async ({ page }) => {
  const control = await mockConsole(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByRole('heading', { name: '控制台', exact: true })).toBeVisible()
  await expect(page.getByRole('heading', { name: '本机登录' })).toHaveCount(0)
  await expect(page.getByAltText('目标机视频')).toBeVisible()
  await expect(page.getByText('由你控制', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: '设备设置', exact: true }).click()
  await expect.poll(() => control.releases).toBe(1)
  await expect(page.getByRole('heading', { name: '设备设置', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: '返回控制台', exact: true })).toBeVisible()
  await page.getByRole('button', { name: '返回控制台', exact: true }).click()
  await expect(page.getByRole('heading', { name: '控制台', exact: true })).toBeVisible()
  await expect(page.getByText('由你控制', { exact: true })).toBeVisible()
  expect(control.grants).toBeGreaterThanOrEqual(2)
})

test('按采集卡能力选择视频格式、分辨率和帧率并保存', async ({ page }) => {
  await mockConsole(page)
  await page.route('**/api/v1/capabilities', route => route.fulfill({ json: {
    video: { state: 'available', value: { modes: [
      { pixel_format: 'MJPG', width: 1280, height: 720, fps: 10 },
      { pixel_format: 'MJPG', width: 1920, height: 1080, fps: 30 },
      { pixel_format: 'YUYV', width: 640, height: 480, fps: 30 },
    ] } },
  } }))
  let saved: ReturnType<typeof configuration> | undefined
  await page.route('**/api/v1/configuration', async route => {
    if (route.request().method() === 'PUT') {
      saved = route.request().postDataJSON()
      return route.fulfill({ json: { configuration: { ...saved, revision: 2 }, restart_required: true } })
    }
    return route.fulfill({ json: { configuration: configuration(), active_revision: 1, restart_required: false } })
  })
  await openSettings(page)
  await page.getByLabel('视频格式').selectOption('YUYV')
  await expect(page.getByLabel('视频分辨率')).toHaveValue('640x480')
  await expect(page.getByLabel('视频帧率')).toHaveValue('30')
  await page.getByRole('button', { name: '保存设置', exact: true }).click()
  await expect(page.getByText('设置已保存，重启服务后生效')).toBeVisible()
  expect(saved?.video_mode).toEqual({ pixel_format: 'YUYV', width: 640, height: 480, fps: 30 })
})

test('设备设置在平板宽度无横向溢出', async ({ page }) => {
  await mockConsole(page)
  for (const width of [620, 768, 1024]) {
    await page.setViewportSize({ width, height: 1000 })
    await openSettings(page)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `width ${width}`).toBe(true)
  }
})
