import { expect, test, type Page } from '@playwright/test'

const configuration = () => ({
  schema_version: 1, revision: 1, session_lifetime_seconds: 28800,
  video_write_timeout_seconds: 5, audit_retention_events: 10000,
  video_mode: { pixel_format: 'MJPG', width: 1280, height: 720, fps: 10 },
  max_video_viewers: 8, max_control_connections: 16,
})

async function mockConsole(page: Page, role = 'admin', meStatus = 200) {
  const control = { grants: 0, releases: 0, messages: [] as string[] }
  await page.context().addCookies([{ name: 'ohmykvm_csrf', value: 'admin-test-csrf', domain: '127.0.0.1', path: '/' }])
  await page.route('**/api/v1/auth/status', route => route.fulfill({ json: { dev_mode: false, initialized: true } }))
  await page.route('**/api/v1/me', route => route.fulfill({ status: meStatus, json: { role } }))
  await page.route('**/api/v1/status', route => route.fulfill({ json: {
    video: { seq: 1, width: 1280, height: 720, fps: 10, viewers: 1 },
    hid: { keys_down: 0, buttons_down: 0, reports: 0 }, lease: { active: false, ttl_ms: 2500 },
  } }))
  await page.addInitScript(() => {
    const original = window.fetch
    window.fetch = async (input, init) => {
      if (input !== '/video/stream.mjpeg') return original(input, init)
      const jpeg = atob(document.createElement('canvas').toDataURL('image/jpeg').split(',')[1])
      return new Response(new ReadableStream({
        start(controller) {
          const part = `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${jpeg.length}\r\nX-Frame-Seq: 1\r\n\r\n${jpeg}\r\n`
          controller.enqueue(Uint8Array.from(part, c => c.charCodeAt(0)))
          init?.signal?.addEventListener('abort', () => controller.close())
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
      control.grants++
      return route.fulfill({ json: { lease_id: 'mock-lease' } })
    }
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

test('管理员管理入口会归还控制权，窄屏设置保留固定视频模式', async ({ page }) => {
  const control = await mockConsole(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await page.getByRole('button', { name: '取得控制权' }).click()
  await expect(page.getByRole('button', { name: '归还控制权' })).toBeVisible()
  await page.getByRole('button', { name: '设置与用户', exact: true }).click()
  await expect.poll(() => control.releases).toBe(1)
  expect(control.grants).toBe(1)
  expect(control.messages.some(message => JSON.parse(message).type === 'release_all')).toBe(true)
  await expect(page.getByText('固定视频模式 MJPG · 1280 × 720 · 10 FPS')).toBeVisible()
  await expect(page.getByRole('img', { name: '目标机视频' })).toHaveCount(0)
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true)
  await page.getByRole('button', { name: '返回控制台' }).click()
  await expect(page.getByRole('button', { name: '取得控制权' })).toBeEnabled()
})

for (const role of ['operator', 'viewer', 'unknown']) {
  test(`${role} 角色没有管理入口`, async ({ page }) => {
    await mockConsole(page, role)
    await page.goto('/', { waitUntil: 'domcontentloaded' })
    await expect(page.getByRole('heading', { name: '控制台', exact: true })).toBeVisible()
    await expect(page.getByRole('button', { name: '设置与用户', exact: true })).toHaveCount(0)
  })
}

test('角色读取被拒绝时不显示管理入口', async ({ page }) => {
  await mockConsole(page)
  let calls = 0
  await page.route('**/api/v1/me', route => route.fulfill({
    status: calls++ === 0 ? 200 : 403, json: { role: 'admin' },
  }))
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  await expect(page.getByRole('heading', { name: '控制台', exact: true })).toBeVisible()
  await expect.poll(() => calls).toBeGreaterThan(1)
  await expect(page.getByRole('button', { name: '设置与用户', exact: true })).toHaveCount(0)
})

test('配置范围验证、冲突载入与重试保存显示重启要求', async ({ page }) => {
  await mockConsole(page)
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
