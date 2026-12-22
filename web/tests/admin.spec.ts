import { expect, test, type Page } from '@playwright/test'

const configuration = () => ({
  schema_version: 1, revision: 1, session_lifetime_seconds: 28800,
  video_write_timeout_seconds: 5, audit_retention_events: 10000,
  video_mode: { pixel_format: 'MJPG', width: 1280, height: 720, fps: 10 },
  max_video_viewers: 8, max_control_connections: 16,
})

async function mockConsole(page: Page, role = 'admin', meStatus = 200, hardwareFps?: number) {
  const control = { grants: 0, releases: 0, polls: 0, messages: [] as string[] }
  await page.context().addCookies([{ name: 'ohmykvm_csrf', value: 'admin-test-csrf', domain: '127.0.0.1', path: '/' }])
  await page.route('**/api/v1/auth/status', route => route.fulfill({ json: { dev_mode: false, initialized: true } }))
  await page.route('**/api/v1/me', route => route.fulfill({ status: meStatus, json: { role } }))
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
      const jpeg = atob(document.createElement('canvas').toDataURL('image/jpeg').split(',')[1])
      return new Response(new ReadableStream({
        start(controller) {
          let seq = 0
          const frame = () => {
            const part = `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${jpeg.length}\r\nX-Frame-Seq: ${++seq}\r\n\r\n${jpeg}\r\n`
            controller.enqueue(Uint8Array.from(part, c => c.charCodeAt(0)))
          }
          frame()
          const timer = setInterval(frame, 500)
          init?.signal?.addEventListener('abort', () => {
            clearInterval(timer)
            controller.close()
          })
        },
      }), { headers: { 'Content-Type': 'multipart/x-mixed-replace; boundary=frame' } })
    }
  })
  await page.routeWebSocket('**/api/v1/control/ws', socket => {
    socket.send(JSON.stringify({ type: 'ready', connection_id: 'mock-connection' }))
    socket.onMessage(message => control.messages.push(String(message)))
  })
  await page.route('**/api/v1/control/lease', route => {
    expect(route.request().headers()['x-csrf-token']).toBe('admin-test-csrf')
    if (route.request().method() === 'POST') {
      expect(route.request().postDataJSON()).toEqual({ connection_id: 'mock-connection' })
      control.grants++
      return route.fulfill({ json: { lease_id: 'mock-lease' } })
    }
    expect(route.request().method()).toBe('DELETE')
    expect(route.request().postDataJSON()).toEqual({ lease_id: 'mock-lease' })
    control.releases++
    return route.fulfill({ status: 204 })
  })
  await page.route('**/api/v1/configuration', route => route.fulfill({ json: {
    configuration: configuration(), active_revision: 1, restart_required: false,
  } }))
  await page.route('**/api/v1/users', route => route.fulfill({ json: {
    users: [{ id: 'admin-1', username: 'admin', role: 'admin' }],
  } }))
  return control
}

async function openSettings(page: Page) {
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await page.getByRole('button', { name: '设置与用户', exact: true }).click()
  await expect(page.getByRole('heading', { name: '设置与用户管理' })).toBeVisible()
  await expect(page.getByLabel('会话有效期（秒）')).toHaveValue('28800')
}

test('管理员进入设置时暂停控制，返回后自动恢复，窄屏设置保留固定视频模式', async ({ page }) => {
  const control = await mockConsole(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const owner = page.getByText('由你控制', { exact: true })
  await expect(owner).toBeVisible()
  await page.getByRole('button', { name: '设置与用户', exact: true }).click()
  await expect.poll(() => control.releases).toBe(1)
  const polls = control.polls
  await expect.poll(() => control.polls).toBeGreaterThan(polls)
  expect(control.grants).toBe(1)
  expect(control.messages.some(message => JSON.parse(message).type === 'release_all')).toBe(true)
  await expect(page.getByText('固定视频模式 MJPG · 1280 × 720 · 10 FPS')).toBeVisible()
  await expect(page.getByRole('img', { name: '目标机视频' })).toHaveCount(0)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  await page.getByRole('button', { name: '返回控制台' }).click()
  await expect(owner).toBeVisible()
  expect(control.grants).toBe(2)
})

for (const role of ['operator', 'viewer', 'unknown']) {
  test(`${role} 角色没有管理入口，${role === 'operator' ? '自动接管' : '不申请控制权'}`, async ({ page }) => {
    const control = await mockConsole(page, role)
    await page.goto('/', { waitUntil: 'domcontentloaded' })
    await expect(page.getByRole('heading', { name: '控制台', exact: true })).toBeVisible()
    await expect(page.getByRole('button', { name: '设置与用户', exact: true })).toHaveCount(0)
    await expect(page.getByAltText('目标机视频')).toBeVisible()
    const lock = page.getByRole('button', { name: '锁定指针' })
    if (role === 'operator') {
      await expect(lock).toBeEnabled()
      expect(control.grants).toBe(1)
    } else {
      await expect.poll(() => control.polls).toBeGreaterThan(1)
      await expect(lock).not.toBeVisible()
      expect(control.grants).toBe(0)
    }
  })
}

test('角色读取被拒绝时不显示管理入口也不申请控制权', async ({ page }) => {
  const control = await mockConsole(page)
  let calls = 0
  await page.route('**/api/v1/me', route => route.fulfill({
    status: calls++ === 0 ? 200 : 403, json: { role: 'admin' },
  }))
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByRole('heading', { name: '控制台', exact: true })).toBeVisible()
  await expect.poll(() => calls).toBeGreaterThan(1)
  await expect(page.getByRole('button', { name: '设置与用户', exact: true })).toHaveCount(0)
  await expect.poll(() => control.polls).toBeGreaterThan(1)
  expect(control.grants).toBe(0)
})

test('后台不申请控制，切到后台后才收到的授权立即归还', async ({ page }) => {
  const control = await mockConsole(page, 'operator')
  await page.addInitScript(() => {
    Object.defineProperty(document, 'hidden', { configurable: true, value: true })
  })
  const setHidden = (hidden: boolean) => page.evaluate(hidden => {
    Object.defineProperty(document, 'hidden', { configurable: true, value: hidden })
    document.dispatchEvent(new Event('visibilitychange'))
  }, hidden)
  let resume!: () => void
  const delayed = new Promise<void>(resolve => { resume = resolve })
  let requests = 0
  await page.route('**/api/v1/control/lease', async route => {
    if (route.request().method() === 'POST' && ++requests === 1) await delayed
    await route.fallback()
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByAltText('目标机视频')).toBeVisible()
  await expect.poll(() => control.polls).toBeGreaterThan(1)
  expect(requests).toBe(0)
  await setHidden(false)
  await expect.poll(() => requests).toBe(1)
  await setHidden(true)
  resume()
  await expect.poll(() => control.releases).toBe(1)
  await expect(page.getByText('由你控制', { exact: true })).not.toBeVisible()
  expect(control.messages).toEqual([])
  await setHidden(false)
  await expect(page.getByText('由你控制', { exact: true })).toBeVisible()
  expect(requests).toBe(2)
})

test('自动接管收到 401 时退出会话，停止重复申请', async ({ page }) => {
  await mockConsole(page, 'operator')
  let requests = 0
  await page.route('**/api/v1/control/lease', route => {
    requests++
    return route.fulfill({ status: 401, json: { error: 'session_required' } })
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByRole('heading', { name: '本机登录' })).toBeVisible()
  await expect(page.getByAltText('目标机视频')).toHaveCount(0)
  expect(requests).toBe(1)
})

test('服务端拒绝控制时继续显示视频，后续轮询不再申请', async ({ page }) => {
  const control = await mockConsole(page, 'operator')
  let requests = 0
  await page.route('**/api/v1/control/lease', route => {
    requests++
    return route.fulfill({ status: 403, json: { error: 'permission_denied' } })
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByText('此账号无键鼠权限')).toBeVisible()
  const polls = control.polls
  await expect.poll(() => control.polls).toBeGreaterThan(polls)
  await expect(page.getByAltText('目标机视频')).toBeVisible()
  expect(requests).toBe(1)
})

test('USB 键鼠不可用时保留视频并延迟重试，恢复后自动接管', async ({ page }) => {
  const control = await mockConsole(page, 'operator')
  let requests = 0
  await page.route('**/api/v1/control/lease', route => {
    if (route.request().method() === 'POST' && ++requests === 1) {
      return route.fulfill({ status: 503, json: { error: 'hid_unavailable' } })
    }
    return route.fallback()
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByText(/USB 键鼠未就绪/)).toBeVisible()
  await expect(page.getByAltText('目标机视频')).toBeVisible()
  const polls = control.polls
  await expect.poll(() => control.polls).toBeGreaterThan(polls)
  expect(requests).toBe(1)
  await expect(page.getByText('由你控制', { exact: true })).toBeVisible({ timeout: 8000 })
  expect(requests).toBe(2)
  expect(control.grants).toBe(1)
})

test('退出指针锁暂停自动控制，点击画面恢复时不转发该次点击', async ({ page }) => {
  const control = await mockConsole(page, 'operator')
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const owner = page.getByText('由你控制', { exact: true })
  await expect(owner).toBeVisible()
  await page.getByRole('button', { name: '锁定指针' }).click()
  await expect(page.getByRole('button', { name: '退出指针锁' })).toBeVisible()
  await page.evaluate(() => document.exitPointerLock())
  await expect.poll(() => control.releases).toBe(1)
  const polls = control.polls
  await expect.poll(() => control.polls).toBeGreaterThan(polls)
  await expect(owner).not.toBeVisible()
  expect(control.grants).toBe(1)
  await page.locator('.video-frame').click()
  await expect(owner).toBeVisible()
  expect(control.grants).toBe(2)
  expect(control.messages.some(message => JSON.parse(message).type === 'mouse_button')).toBe(false)
})

test('显示硬件帧率，设置冲突重试后保留数据库视频模式并提示重启', async ({ page }) => {
  await mockConsole(page, 'admin', 200, 30)
  let current = configuration()
  let saves = 0
  const sent: ReturnType<typeof configuration>[] = []
  await page.route('**/api/v1/configuration', route => {
    if (route.request().method() === 'PUT') {
      expect(route.request().headers()['x-csrf-token']).toBe('admin-test-csrf')
      const body = route.request().postDataJSON()
      sent.push(body)
      if (saves++ === 0) {
        current = { ...current, revision: 2, session_lifetime_seconds: 600 }
        return route.fulfill({ status: 409, json: { error: 'configuration_conflict' } })
      }
      expect(body.revision).toBe(2)
      current = { ...body, revision: 3 }
      return route.fulfill({ json: { configuration: current, restart_required: true } })
    }
    return route.fulfill({ json: { configuration: current, active_revision: 1, restart_required: current.revision > 1 } })
  })
  await openSettings(page)
  await expect(page.getByText('固定视频模式 MJPG · 1280 × 720 · 30 FPS')).toBeVisible()
  const lifetime = page.getByLabel('会话有效期（秒）')
  await lifetime.fill('299')
  await page.getByRole('button', { name: '保存设置', exact: true }).click()
  await expect(page.getByRole('alert')).toContainText('300–28800 的整数')
  expect(saves).toBe(0)
  await lifetime.fill('900')
  await page.getByRole('button', { name: '保存设置', exact: true }).click()
  await expect(page.getByRole('alert')).toContainText('已载入最新版本')
  await expect(lifetime).toHaveValue('600')
  await lifetime.fill('1200')
  await page.getByRole('button', { name: '保存设置', exact: true }).click()
  await expect(page.getByText('设置已保存，重启服务后生效')).toBeVisible()
  await expect(page.getByText(/有待生效的设置，需要重启服务/)).toBeVisible()
  expect(sent[1]).toMatchObject({ revision: 2, session_lifetime_seconds: 1200, video_mode: configuration().video_mode })
})

test('按采集卡能力选择视频格式、分辨率和帧率并保存', async ({ page }) => {
  await mockConsole(page)
  await page.route('**/api/v1/capabilities', route => route.fulfill({ json: {
    video: { state: 'available', value: { transport: 'v4l2-ctl', modes: [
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
    return route.fallback()
  })
  await openSettings(page)
  await page.getByLabel('视频格式').selectOption('YUYV')
  await expect(page.getByLabel('视频分辨率')).toHaveValue('640x480')
  await expect(page.getByLabel('视频帧率')).toHaveValue('30')
  await page.getByRole('button', { name: '保存设置', exact: true }).click()
  await expect(page.getByText('设置已保存，重启服务后生效')).toBeVisible()
  expect(saved?.video_mode).toEqual({ pixel_format: 'YUYV', width: 640, height: 480, fps: 30 })
})

test('创建用户、更新时省略空密码、删除确认及最后管理员冲突', async ({ page }) => {
  await mockConsole(page)
  let users = [{ id: 'admin-1', username: 'admin', role: 'admin' }]
  let deletes = 0
  const password = 'user-management-password-012345'
  await page.route('**/api/v1/users', route => {
    if (route.request().method() === 'POST') {
      expect(route.request().headers()['x-csrf-token']).toBe('admin-test-csrf')
      expect(route.request().postDataJSON()).toEqual({ username: 'new-viewer', password, role: 'viewer' })
      users = [...users, { id: 'viewer-1', username: 'new-viewer', role: 'viewer' }]
      return route.fulfill({ status: 201, json: users[1] })
    }
    return route.fulfill({ json: { users } })
  })
  await page.route('**/api/v1/users/*', route => {
    expect(route.request().headers()['x-csrf-token']).toBe('admin-test-csrf')
    if (route.request().url().endsWith('/admin-1')) {
      return route.fulfill({ status: 409, json: { error: 'user_conflict' } })
    }
    if (route.request().method() === 'PUT') {
      expect(route.request().postDataJSON()).toEqual({ role: 'operator' })
      users[1].role = 'operator'
      return route.fulfill({ json: users[1] })
    }
    deletes++
    users = users.filter(user => user.id !== 'viewer-1')
    return route.fulfill({ status: 204 })
  })
  await openSettings(page)
  await page.getByLabel('新用户账号').fill('new-viewer')
  await page.getByLabel('初始密码').fill(password)
  await page.getByRole('button', { name: '创建用户', exact: true }).click()
  await expect(page.getByText('用户已创建', { exact: true })).toBeVisible()
  await expect(page.getByLabel('初始密码')).toHaveValue('')
  await page.getByRole('button', { name: '编辑用户 new-viewer' }).click()
  await page.getByRole('combobox', { name: '用户角色', exact: true }).selectOption('operator')
  await page.getByRole('button', { name: '保存用户' }).click()
  await expect(page.getByText('用户已更新，受影响用户的会话已撤销')).toBeVisible()
  await page.getByRole('button', { name: '删除用户 new-viewer' }).click()
  expect(deletes).toBe(0)
  await page.getByRole('button', { name: '取消删除' }).click()
  expect(deletes).toBe(0)
  await page.getByRole('button', { name: '删除用户 new-viewer' }).click()
  await page.getByRole('button', { name: '确认删除', exact: true }).click()
  await expect(page.getByRole('button', { name: '删除用户 new-viewer' })).toHaveCount(0)
  expect(deletes).toBe(1)
  await page.getByRole('button', { name: '删除用户 admin' }).click()
  await page.getByRole('button', { name: '确认删除', exact: true }).click()
  await expect(page.getByRole('alert')).toContainText('至少一位管理员')
  expect(await page.evaluate(() => JSON.stringify(localStorage))).not.toContain(password)
})

test('管理请求失去授权后结束会话', async ({ page }) => {
  await mockConsole(page)
  await page.route('**/api/v1/configuration', route => route.fulfill({ status: 401, json: { error: 'session_required' } }))
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await page.getByRole('button', { name: '设置与用户', exact: true }).click()
  await expect(page.getByRole('heading', { name: '本机登录' })).toBeVisible()
  await expect(page.getByRole('heading', { name: '设置与用户管理' })).toHaveCount(0)
})


test('平板宽度的管理员导航与控制台不溢出', async ({ page }) => {
  await mockConsole(page)
  for (const width of [620, 621, 768, 850, 1024]) {
    await page.setViewportSize({ width, height: 1000 })
    await page.goto('/', { waitUntil: 'domcontentloaded' })
    await expect(page.getByRole('button', { name: '设置与用户', exact: true })).toBeVisible()
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `width ${width}`).toBe(true)
  }
})
