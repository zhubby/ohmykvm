import { expect, test, type Locator } from '@playwright/test'

async function contrast(locator: Locator) {
  return locator.evaluate(element => {
    type Color = [number, number, number, number]
    const canvas = document.createElement('canvas')
    canvas.width = canvas.height = 1
    const context = canvas.getContext('2d', { willReadFrequently: true })!
    const parse = (value: string): Color => {
      context.clearRect(0, 0, 1, 1)
      context.fillStyle = value
      context.fillRect(0, 0, 1, 1)
      const channels = context.getImageData(0, 0, 1, 1).data
      return [channels[0], channels[1], channels[2], channels[3] / 255]
    }
    const over = (front: Color, back: Color): Color => {
      const alpha = front[3] + back[3] * (1 - front[3])
      return [
        (front[0] * front[3] + back[0] * back[3] * (1 - front[3])) / alpha,
        (front[1] * front[3] + back[1] * back[3] * (1 - front[3])) / alpha,
        (front[2] * front[3] + back[2] * back[3] * (1 - front[3])) / alpha,
        alpha,
      ]
    }
    const luminance = (color: Color) => color.slice(0, 3).reduce((sum, value, index) => {
      const channel = value / 255
      return sum + (channel <= 0.04045 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4)
        * [0.2126, 0.7152, 0.0722][index]
    }, 0)
    const ancestors: Element[] = []
    for (let current: Element | null = element; current; current = current.parentElement) ancestors.unshift(current)
    let background: Color = [0, 0, 0, 1]
    for (const ancestor of ancestors) background = over(parse(getComputedStyle(ancestor).backgroundColor), background)
    const foreground = over(parse(getComputedStyle(element).color), background)
    const light = luminance(foreground)
    const dark = luminance(background)
    return (Math.max(light, dark) + 0.05) / (Math.min(light, dark) + 0.05)
  })
}

const viewports = [
  { name: 'desktop', width: 1440, height: 1000 },
  { name: 'mobile', width: 390, height: 844 },
  { name: 'small-mobile', width: 320, height: 800 },
]

for (const viewport of viewports) {
  test(`${viewport.name} 控制台布局、对比度和操作保持可用`, async ({ page }, testInfo) => {
    await page.setViewportSize({ width: viewport.width, height: viewport.height })
    await page.goto('/', { waitUntil: 'domcontentloaded' })
    const title = page.getByRole('heading', { name: '控制台', exact: true })
    const videoTitle = page.getByRole('heading', { name: '模拟画面', exact: true })
    const image = page.getByAltText('目标机视频')
    const owner = page.getByText('由你控制', { exact: true })
    const lock = page.getByRole('button', { name: '锁定指针', exact: true })
    const fullscreen = page.getByRole('button', { name: '全屏', exact: true })
    const logout = page.getByRole('button', { name: '退出会话', exact: true })

    await expect(title).toBeVisible()
    await expect(page).toHaveTitle(/^OhMyKVM \/ /)
    await expect(page.locator('.topbar .brand-name')).toHaveText('OhMyKVM')
    await expect(page.locator('.footer-version')).toHaveText(/^OhMyKVM \/ v/)
    await expect(image).toHaveJSProperty('naturalWidth', 1280)
    await expect(owner).toBeVisible()
    await expect(lock).toBeEnabled()
    await expect.poll(async () => {
      const response = await page.request.get('/api/v1/status')
      const status = await response.json()
      return status.video.viewers >= 1 && status.video.seq > 0
    }).toBe(true)
    await expect(page.locator('.stream-sequence')).not.toHaveText('#000000')
    await expect(fullscreen).toBeEnabled()
    await expect(logout).toBeEnabled()
    await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)

    expect(await contrast(title), 'Main heading contrast').toBeGreaterThanOrEqual(7)
    expect(await contrast(videoTitle), 'Video heading contrast').toBeGreaterThanOrEqual(7)
    expect(await contrast(owner), 'Control state contrast').toBeGreaterThanOrEqual(4.5)
    expect(await contrast(lock), 'Pointer lock button text contrast').toBeGreaterThanOrEqual(4.5)

    for (const target of [image, owner, lock, fullscreen, logout]) {
      const bounds = await target.boundingBox()
      expect(bounds).not.toBeNull()
      expect(bounds!.x).toBeGreaterThanOrEqual(0)
      expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(viewport.width + 1)
    }

    await page.screenshot({ path: testInfo.outputPath(`console-${viewport.name}.png`), fullPage: true, animations: 'disabled' })

    await page.locator('.video-frame').click()
    await expect(page.locator('.video-frame')).toBeFocused()
  })
}

for (const viewport of viewports.slice(0, 2)) {
  test(`${viewport.name} 登录表单保持可读且没有横向溢出`, async ({ page }, testInfo) => {
    await page.setViewportSize({ width: viewport.width, height: viewport.height })
    await page.route('**/api/v1/auth/status', route => route.fulfill({ json: { dev_mode: false, initialized: true } }))
    await page.route('**/api/v1/me', route => route.fulfill({ status: 401, json: { error: 'session_required' } }))
    await page.goto('/', { waitUntil: 'domcontentloaded' })

    const title = page.getByRole('heading', { name: '本机登录', exact: true })
    await expect(title).toBeVisible()
    await expect(page).toHaveTitle(/^OhMyKVM \/ /)
    const intro = page.getByRole('region', { name: 'OhMyKVM 远程控制', exact: true })
    await expect(intro.locator('.brand-name')).toHaveText('OhMyKVM')
    await expect(intro.locator('.auth-intro-footer')).toContainText('OhMyKVM')
    await expect(page.getByLabel('账号', { exact: true })).toBeEnabled()
    await expect(page.getByLabel('密码', { exact: true })).toBeEnabled()
    expect(await contrast(title), 'Authentication heading contrast').toBeGreaterThanOrEqual(7)
    expect(await contrast(page.getByRole('button', { name: '登录', exact: true })), 'Authentication action contrast').toBeGreaterThanOrEqual(4.5)
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true)
    await page.screenshot({ path: testInfo.outputPath(`login-${viewport.name}.png`), fullPage: true, animations: 'disabled' })
  })
}
