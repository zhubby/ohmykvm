import { expect, test, type Page } from '@playwright/test'

const configuration = () => ({
  schema_version: 1, revision: 1, session_lifetime_seconds: 28800,
  video_write_timeout_seconds: 5, audit_retention_events: 10000,
  video_mode: { pixel_format: 'MJPG', width: 1280, height: 720, fps: 10 },
  max_video_viewers: 8, max_control_connections: 16,
})

async function mockConsole(page: Page) {
  const control = { grants: 0, releases: 0 }
  await page.context().addCookies([{ name: 'ohmykvm_csrf', value: 'anonymous-test-csrf', domain: '127.0.0.1', path: '/' }])
  await page.route('**/api/v1/status', route => route.fulfill({ json: {
    mode: 'hardware', video: { seq: 1, width: 1280, height: 720, fps: 10, viewers: 1 },
    hid: { keys_down: 0, buttons_down: 0, reports: 0 }, lease: { active: control.grants > control.releases, ttl_ms: 2500 },
  } }))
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
          const frame = () => controller.enqueue(Uint8Array.from(`--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${jpeg.length}\r\nX-Frame-Seq: ${++seq}\r\n\r\n${jpeg}\r\n`, c => c.charCodeAt(0)))
          frame()
          const timer = setInterval(frame, 500)
          init?.signal?.addEventListener('abort', () => { clearInterval(timer); controller.close() })
        },
      }), { headers: { 'Content-Type': 'multipart/x-mixed-replace; boundary=frame' } })
    }
  })
  await page.routeWebSocket('**/api/v1/control/ws', socket => socket.send(JSON.stringify({ type: 'ready', connection_id: 'anonymous-connection' })))
  await page.route('**/api/v1/control/lease', route => {
    if (route.request().method() === 'POST') {
      control.grants++
      return route.fulfill({ json: { lease_id: 'anonymous-lease' } })
    }
    control.releases++
    return route.fulfill({ status: 204 })
  })
  await page.route('**/api/v1/configuration', route => route.fulfill({ json: { configuration: configuration(), active_revision: 1, restart_required: false } }))
  await page.route('**/api/v1/capabilities', route => route.fulfill({ json: { video: { state: 'available', value: { modes: [
    { pixel_format: 'MJPG', width: 1280, height: 720, fps: 10 },
    { pixel_format: 'MJPG', width: 1280, height: 720, fps: 15 },
    { pixel_format: 'MJPG', width: 1920, height: 1080, fps: 30 },
    { pixel_format: 'MJPG', width: 1920, height: 1080, fps: 60 },
    { pixel_format: 'YUYV', width: 640, height: 480, fps: 30 },
  ] } } } }))
  return control
}

test('视频设置集中在画面右侧工具栏并可收起', async ({ page }) => {
  await mockConsole(page)
  let saved: unknown
  await page.route('**/api/v1/configuration', async route => {
    if (route.request().method() === 'PUT') {
      saved = route.request().postDataJSON()
      return route.fulfill({ json: { configuration: { ...configuration(), video_mode: saved && (saved as { video_mode: unknown }).video_mode, revision: 2 }, restart_required: true } })
    }
    return route.fulfill({ json: { configuration: configuration(), active_revision: 1, restart_required: false } })
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByRole('heading', { name: '控制台', exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: '设备设置', exact: true })).toHaveCount(0)
  await expect(page.getByText('服务设置', { exact: true })).toHaveCount(0)
  await page.getByRole('button', { name: '视频设置', exact: true }).click()
  await expect(page.getByRole('dialog', { name: '视频设置面板' })).toBeVisible()
  await page.getByRole('group', { name: '视频分辨率' }).getByRole('button', { name: '1920 × 1080' }).click()
  await expect(page.getByRole('button', { name: '应用视频模式' })).toBeEnabled()
  await page.getByRole('button', { name: '应用视频模式' }).click()
  await expect(page.getByText('已保存，重启服务后生效')).toBeVisible()
  expect(saved).toMatchObject({ video_mode: { pixel_format: 'MJPG', width: 1920, height: 1080, fps: 30 } })
  await page.getByRole('button', { name: '收起工具栏' }).click()
  await expect(page.getByRole('button', { name: '展开工具栏' })).toBeVisible()
  await expect(page.getByRole('dialog', { name: '视频设置面板' })).toHaveCount(0)
})

test('视频设置支持格式、分辨率和帧率切换并提交所选模式', async ({ page }) => {
  await mockConsole(page)
  let saved: { video_mode?: { pixel_format: string; width: number; height: number; fps: number } } | undefined
  await page.route('**/api/v1/configuration', async route => {
    if (route.request().method() === 'PUT') {
      saved = route.request().postDataJSON() as typeof saved
      return route.fulfill({ json: { configuration: { ...configuration(), video_mode: saved?.video_mode, revision: 2 }, restart_required: false } })
    }
    return route.fulfill({ json: { configuration: configuration(), active_revision: 1, restart_required: false } })
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByText('由你控制', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: '视频设置', exact: true }).click()
  const settings = page.getByRole('dialog', { name: '视频设置面板' })
  await expect(settings).toBeVisible()

  await settings.getByRole('group', { name: '视频格式' }).getByRole('button', { name: 'YUYV' }).click()
  await expect(settings.getByRole('group', { name: '视频分辨率' }).getByRole('button', { name: '640 × 480' })).toHaveClass(/is-selected/)
  await settings.getByRole('group', { name: '视频格式' }).getByRole('button', { name: 'MJPG' }).click()
  await settings.getByRole('group', { name: '视频分辨率' }).getByRole('button', { name: '1920 × 1080' }).click()
  await settings.getByRole('group', { name: '视频帧率' }).getByRole('button', { name: '60 FPS' }).click()
  await expect(page.getByRole('button', { name: '应用视频模式' })).toBeEnabled()
  await page.getByRole('button', { name: '应用视频模式' }).click()
  await expect(page.getByText('视频模式已更新')).toBeVisible()
  expect(saved).toMatchObject({ video_mode: { pixel_format: 'MJPG', width: 1920, height: 1080, fps: 60 } })
})

test('工具栏在短屏保持单页、操作按钮同排且面板互斥', async ({ page }) => {
  await mockConsole(page)
  await page.setViewportSize({ width: 667, height: 320 })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByText('由你控制', { exact: true })).toBeVisible()

  const toolbar = page.locator('.floating-tools')
  const operationButtons = [
    toolbar.getByRole('button', { name: '锁定指针', exact: true }),
    toolbar.getByRole('button', { name: '释放控制权', exact: true }),
    toolbar.getByRole('button', { name: '全屏', exact: true }),
    toolbar.getByRole('button', { name: '设备状态', exact: true }),
    toolbar.getByRole('button', { name: '视频设置', exact: true }),
  ]
  for (const button of operationButtons) await expect(button).toBeVisible()
  const boxes = await Promise.all(operationButtons.map(button => button.boundingBox()))
  expect(boxes.every(Boolean)).toBe(true)
  const firstY = boxes[0]!.y
  expect(boxes.every(box => Math.abs(box!.y - firstY) <= 2)).toBe(true)
  expect(await page.evaluate(() => document.documentElement.scrollHeight <= innerHeight + 1)).toBe(true)

  await toolbar.getByRole('button', { name: '视频设置', exact: true }).click()
  await expect(page.getByRole('dialog', { name: '视频设置面板' })).toBeVisible()
  await toolbar.getByRole('button', { name: '设备状态', exact: true }).click()
  await expect(page.getByRole('dialog', { name: '视频设置面板' })).toHaveCount(0)
  await expect(page.getByRole('complementary', { name: '设备状态' })).toBeVisible()
  await toolbar.getByRole('button', { name: '视频设置', exact: true }).click()
  await expect(page.getByRole('complementary', { name: '设备状态' })).toHaveCount(0)
  await expect(page.getByRole('dialog', { name: '视频设置面板' })).toBeVisible()

  await toolbar.getByRole('button', { name: '收起工具栏', exact: true }).click()
  await expect(page.getByRole('button', { name: '展开工具栏', exact: true })).toBeVisible()
  await expect(page.getByRole('dialog', { name: '视频设置面板' })).toHaveCount(0)
  await expect(page.getByRole('complementary', { name: '设备状态' })).toHaveCount(0)
  await toolbar.getByRole('button', { name: '展开工具栏', exact: true }).click()
  await expect(toolbar.getByRole('button', { name: '视频设置', exact: true })).toBeVisible()
})

test('工具栏在平板和移动宽度不产生横向溢出', async ({ page }) => {
  await mockConsole(page)
  for (const [width, height] of [[320, 568], [390, 844], [620, 900], [768, 900], [1024, 900]]) {
    await page.setViewportSize({ width, height })
    await page.goto('/', { waitUntil: 'domcontentloaded' })
    await expect(page.getByRole('button', { name: '视频设置', exact: true })).toBeVisible()
    await page.getByRole('button', { name: '视频设置', exact: true }).click()
    const panel = page.getByRole('dialog', { name: '视频设置面板' })
    const bounds = await panel.boundingBox()
    expect(bounds, `width ${width}`).not.toBeNull()
    expect(bounds!.x, `width ${width}`).toBeGreaterThanOrEqual(0)
    expect(bounds!.x + bounds!.width, `width ${width}`).toBeLessThanOrEqual(width)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `width ${width}`).toBe(true)
  }
})
